#![cfg(target_arch = "wasm32")]

use std::{cell::Cell, rc::Rc, sync::Once};

use js_sys::{Array, Function, Reflect, Uint8Array};
use kithara::{
    events::TrackId,
    platform::{
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    },
    play::PlayError,
    queue::QueueError,
};
use kithara_ffi::{
    item::AudioPlayerItem,
    observer::{PlayerObserver, SeekCallback},
    player::AudioPlayer,
};
use kithara_test_utils::{test::OutputStartupProbe, wait_until};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_test::wasm_bindgen_test;

mod decode;
mod decode_item;
mod encode;
mod encode_item;
mod enums;
mod marshal;

mod types {
    pub(crate) use kithara_ffi::types::*;
}

use types::{
    FfiDecodeErrorKind, FfiError, FfiItemConfig, FfiItemEvent, FfiKeySource, FfiPlayerEvent,
    FfiStretchBackendKind, FfiTrackFailureKind, FfiTrackStatus,
};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_SAFE_INTEGER_F64: f64 = 9_007_199_254_740_991.0;

fn surface_player() -> AudioPlayer {
    static STARTUP: Once = Once::new();
    STARTUP.call_once(|| {
        thread::set_wasm_shim_name("wasm-bindgen-test");
        kithara_ffi::web::bindings::setup().expect("browser bindings initialized");
    });
    AudioPlayer::new_js()
}

fn surface_fixture_url() -> String {
    let wav = Uint8Array::from(
        &b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data\x02\0\0\0\0\0"[..],
    );
    let blob = web_sys::Blob::new_with_u8_array_sequence(&Array::of1(&wav)).expect("WAV blob");
    let url_type = Reflect::get(&js_sys::global(), &JsValue::from_str("URL")).expect("URL type");
    let create_url = Reflect::get(&url_type, &JsValue::from_str("createObjectURL"))
        .expect("createObjectURL")
        .dyn_into::<Function>()
        .expect("createObjectURL function");
    let url = create_url
        .call1(&url_type, &blob)
        .expect("create WAV URL")
        .as_string()
        .expect("WAV URL string");
    url
}

async fn surface_ids_fixture() -> (AudioPlayer, String, f64) {
    let url = surface_fixture_url();
    let player = surface_player();
    let id = player.insert_js(url.clone(), -1.0).expect("insert fixture");
    wait_until(Duration::from_secs(5), "fixture insertion", || {
        player.tick_js();
        player.item_count_js() == 1
    })
    .await
    .expect("owner admits fixture insertion");
    (player, url, id)
}

#[wasm_bindgen_test]
async fn surface_ids_fractional_track_id_cannot_remove_known_item() {
    let (player, _, id) = surface_ids_fixture().await;

    assert!(player.remove_js(id + 0.5).is_err());
    assert_eq!(player.item_count_js(), 1);
    player.remove_js(id).expect("remove exact fixture id");
    assert_eq!(player.item_count_js(), 1, "removal needs the owner verdict");
    wait_until(Duration::from_secs(5), "fixture removal", || {
        player.tick_js();
        player.item_count_js() == 0
    })
    .await
    .expect("owner removes exact fixture id");
    assert_eq!(player.item_count_js(), 0);
}

#[wasm_bindgen_test]
async fn surface_ids_insert_requires_known_anchor_and_preserves_negative_head() {
    let (player, url, first) = surface_ids_fixture().await;

    assert!(player.insert_js(url.clone(), first + 1.0).is_err());
    assert_eq!(player.item_count_js(), 1);
    let tail = player.insert_js(url.clone(), first).expect("known anchor");
    wait_until(Duration::from_secs(5), "tail insertion", || {
        player.tick_js();
        player.item_count_js() == 2
    })
    .await
    .expect("owner admits tail insertion");
    let head = player.insert_js(url, -2.0).expect("negative head anchor");
    wait_until(Duration::from_secs(5), "head insertion", || {
        player.tick_js();
        player.item_count_js() == 3
    })
    .await
    .expect("owner admits head insertion");
    let ids: Vec<f64> = player
        .items()
        .iter()
        .map(|item| num_traits::cast(item.queue_id().as_u64()).expect("safe fixture id"))
        .collect();
    assert_eq!(ids, [head, first, tail]);
}

#[wasm_bindgen_test]
async fn surface_ids_malformed_insert_anchor_leaves_queue_unchanged() {
    let (player, url, id) = surface_ids_fixture().await;

    for raw in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        id + 0.5,
        -0.5,
        MAX_SAFE_INTEGER_F64 + 1.0,
        f64::MAX,
        -f64::MAX,
    ] {
        assert!(player.insert_js(url.clone(), raw).is_err(), "anchor {raw}");
        assert_eq!(player.item_count_js(), 1, "anchor {raw}");
    }
}

#[wasm_bindgen_test]
async fn surface_ids_malformed_observer_id_is_rejected() {
    let (player, _, id) = surface_ids_fixture().await;
    let callback = Function::new_no_args("");
    let observer = player
        .add_item_observer_js(id, callback.into())
        .expect("add item observer");

    for raw in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        observer + 0.5,
        -1.0,
        MAX_SAFE_INTEGER_F64 + 1.0,
    ] {
        assert!(
            player.remove_item_observer_js(id, raw).is_err(),
            "observer {raw}"
        );
    }
    player
        .remove_item_observer_js(id, observer)
        .expect("remove exact observer id");
}

#[wasm_bindgen_test]
async fn surface_dependent_commands_share_owner_order_before_publication() {
    let player = Arc::new(surface_player());
    let url = surface_fixture_url();
    let events = Arc::new(Mutex::new(Vec::new()));
    player.set_observer(Arc::new(Events(Arc::clone(&events))));
    player
        .set_action_at_item_end_js("none".to_owned())
        .expect("queue end policy");
    let first = player.append_js(url.clone()).expect("post append");
    player
        .select_js(first)
        .expect("select the earlier pending append");
    let tail = player
        .insert_js(url.clone(), first)
        .expect("insert after the earlier pending append");
    let disposable = player.append_js(url).expect("post disposable append");
    player
        .remove_js(disposable)
        .expect("remove the earlier pending append");
    let observer = player
        .add_item_observer_js(first, Function::new_no_args("").into())
        .expect("observe the retained pending caller object");
    player
        .remove_item_observer_js(first, observer)
        .expect("remove pending item observer");
    player
        .analyze_js(first)
        .expect("analysis waits for the earlier append admission");
    assert_eq!(
        player.item_count_js(),
        0,
        "commands do not publish membership"
    );
    assert!(
        player.items().is_empty(),
        "getters use only the owner snapshot"
    );
    assert!(player.remove_js(first + 0.5).is_err());
    assert!(player.select_js(first + 0.5).is_err());
    assert!(player.select_js(MAX_SAFE_INTEGER_F64).is_err());
    assert!(
        player
            .insert_js(surface_fixture_url(), MAX_SAFE_INTEGER_F64)
            .is_err()
    );
    wait_until(Duration::from_secs(5), "dependent owner commands", || {
        player.tick_js();
        player.item_count_js() == 2
            && events.lock().iter().any(|event| {
                matches!(event, FfiPlayerEvent::TrackRemoved { item_id }
                if item_id.as_u64() == num_traits::cast::<f64, u64>(disposable).expect("safe id"))
            })
    })
    .await
    .expect("the owner applies dependent commands in posted order");
    let ids: Vec<f64> = player
        .items()
        .iter()
        .map(|item| num_traits::cast(item.queue_id().as_u64()).expect("safe id"))
        .collect();
    assert_eq!(ids, [first, tail]);
    let error = events.lock().iter().find_map(|event| match event {
        FfiPlayerEvent::Error { error } => Some(error.clone()),
        _ => None,
    });
    assert_eq!(
        error, None,
        "known pending command targets must reach owner validation in order"
    );
}

fn caller_item(url: &str) -> Arc<AudioPlayerItem> {
    AudioPlayerItem::new(FfiItemConfig {
        url: url.to_owned(),
        abr_mode: None,
        beat_grid: None,
        headers: None,
        audio_id: None,
        uuid_i64: None,
        is_live_stream: false,
        preferred_peak_bitrate: 0.0,
        preferred_peak_bitrate_expensive: 0.0,
    })
}

struct Events(Arc<Mutex<Vec<FfiPlayerEvent>>>);

impl PlayerObserver for Events {
    fn on_event(&self, event: FfiPlayerEvent) {
        self.0.lock().push(event);
    }
}

struct Seeks(Arc<Mutex<Vec<bool>>>);

impl SeekCallback for Seeks {
    fn on_complete(&self, finished: bool) {
        self.0.lock().push(finished);
    }
}

#[wasm_bindgen_test]
async fn surface_settings_follow_owner_publication_and_report_refusal() {
    assert!(thread::is_main_thread());
    let probe = OutputStartupProbe::new().expect("observe browser output startup");
    let player = Arc::new(surface_player());
    let events = Arc::new(Mutex::new(Vec::new()));
    player.set_observer(Arc::new(Events(Arc::clone(&events))));
    let original_rate = player.playing_rate();
    let original_volume = player.volume();
    player
        .set_playing_rate_js(0.0)
        .expect("admit speed command");
    player.set_volume_js(0.25).expect("admit volume command");
    player.set_muted_js(true).expect("admit mute command");
    assert_eq!(
        player.playing_rate(),
        original_rate,
        "enqueue must not publish speed"
    );
    assert_eq!(
        player.volume(),
        original_volume,
        "enqueue must not publish volume"
    );
    assert!(!player.is_muted(), "enqueue must not publish mute");
    let document = web_sys::window()
        .expect("browser window")
        .document()
        .expect("browser document");
    let ready = wait_until(Duration::from_secs(5), "owner settings", || {
        player.tick_js();
        // The backend installs its resume listener after the worklet starts.
        let click = web_sys::Event::new("click").expect("build a click event");
        document.dispatch_event(&click).expect("dispatch the click");
        player.playing_rate() == kithara::play::MIN_SPEED
            && player.volume() == 0.25
            && player.is_muted()
    })
    .await;
    let diagnostic = probe.snapshot().await;
    wasm_bindgen_test::console_log!("OUTPUT_DIAGNOSTIC {diagnostic:?}");
    ready.unwrap_or_else(|error| {
        panic!(
            "{error}; rate={}, volume={}, muted={}, process_calls={}, events={:?}",
            player.playing_rate(),
            player.volume(),
            player.is_muted(),
            player.rt_process_calls_js(),
            *events.lock(),
        )
    });
    player
        .set_volume_js(0.75)
        .expect("admit volume while muted");
    wait_until(Duration::from_secs(5), "muted volume", || {
        player.tick_js();
        player.volume() == 0.75 && player.is_muted()
    })
    .await
    .expect("the owner keeps volume independent of mute");
    player.set_muted_js(false).expect("admit unmute");
    wait_until(Duration::from_secs(5), "unmuted volume", || {
        player.tick_js();
        player.volume() == 0.75 && !player.is_muted()
    })
    .await
    .expect("unmute keeps the confirmed volume");
    assert!(player.set_playing_rate_js(f32::NAN).is_err());
    assert_eq!(player.playing_rate(), kithara::play::MIN_SPEED);
    let bands = player.eq_band_count();
    let expected = PlayError::EqBandOutOfRange {
        band: bands as usize,
        bands: bands as usize,
    }
    .to_string();
    player
        .set_eq_gain_js(bands, 3.0)
        .expect("admit command before the owner checks the band");
    wait_until(Duration::from_secs(5), "EQ owner refusal", || {
        player.tick_js();
        events.lock().iter().any(|event| {
            matches!(event,
            FfiPlayerEvent::Error { error } if error == &expected)
        })
    })
    .await
    .expect("the original owner error reaches the public observer");
    assert_eq!(player.eq_band_count(), bands);
    assert_eq!(player.eq_gain(0), 0.0);
    let completions = Arc::new(Mutex::new(Vec::new()));
    player.seek(0.0, None, Arc::new(Seeks(Arc::clone(&completions))));
    assert!(
        completions.lock().is_empty(),
        "seek waits for the owner answer"
    );
    wait_until(Duration::from_secs(5), "seek owner answer", || {
        player.tick_js();
        *completions.lock() == [true]
    })
    .await
    .expect("owner completion reaches the main-thread callback");
    assert_eq!(player.snapshot().current_time, Some(0.0));
    assert_eq!(player.snapshot().duration, None);
}

/// Requires the browser main thread and real clock (`flash=off`): `QueueBridge`,
/// DOM click dispatch, and live `WebAudio` cannot run in a dedicated worker.
#[wasm_bindgen_test]
async fn surface_player_rate_validates_clamps_and_publishes_on_accept() {
    assert!(thread::is_main_thread());
    let player = Arc::new(surface_player());
    let events = Arc::new(Mutex::new(Vec::new()));
    player.set_observer(Arc::new(Events(Arc::clone(&events))));
    let document = web_sys::window()
        .expect("browser window")
        .document()
        .expect("browser document");

    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let expected = PlayError::InvalidParameter {
            name: "speed".to_owned(),
            value: bad,
        }
        .to_string();
        let rust_err = player.set_playing_rate(bad);
        assert!(
            matches!(&rust_err, Err(FfiError::InvalidArgument { reason }) if reason == &expected),
            "nonfinite rate {bad} must fail with owner message: {rust_err:?}"
        );
        let js_err = player
            .set_playing_rate_js(bad)
            .expect_err("JS setter must reject nonfinite rate immediately");
        let js_msg = js_err.as_string().unwrap_or_default();
        assert!(
            js_msg.contains(&expected),
            "JS error {js_msg:?} must carry owner message {expected:?}"
        );
        assert_eq!(player.playing_rate(), 1.0);
        assert_eq!(player.playing_rate_js(), 1.0);
        assert_eq!(player.snapshot().playing_rate, 1.0);
    }

    player
        .set_playing_rate(1.5)
        .expect("admit finite rate through shared facade");
    assert_eq!(
        player.playing_rate(),
        1.0,
        "submission must not rewrite playing_rate before owner acceptance"
    );
    assert_eq!(
        player.playing_rate_js(),
        1.0,
        "submission must not rewrite JS playing_rate before owner acceptance"
    );
    assert_eq!(
        player.snapshot().playing_rate,
        1.0,
        "submission must not rewrite snapshot before owner acceptance"
    );
    wait_until(Duration::from_secs(5), "accepted 1.5x playing rate", || {
        player.tick_js();
        let click = web_sys::Event::new("click").expect("build a click event");
        document.dispatch_event(&click).expect("dispatch the click");
        player.playing_rate() == 1.5
            && player.playing_rate_js() == 1.5
            && player.snapshot().playing_rate == 1.5
    })
    .await
    .expect("owner publishes accepted 1.5x playing rate");

    player
        .set_playing_rate_js(0.0)
        .expect("admit zero rate for owner clamp");
    wait_until(Duration::from_secs(5), "clamped zero rate", || {
        player.tick_js();
        let click = web_sys::Event::new("click").expect("build a click event");
        document.dispatch_event(&click).expect("dispatch the click");
        player.playing_rate() == kithara::play::MIN_SPEED
            && player.playing_rate_js() == kithara::play::MIN_SPEED
            && player.snapshot().playing_rate == kithara::play::MIN_SPEED
    })
    .await
    .expect("owner clamps zero rate to MIN_SPEED");

    player.set_playing_rate(0.75).expect("admit 0.75x rate");
    wait_until(Duration::from_secs(5), "0.75x rate", || {
        player.tick_js();
        player.playing_rate() == 0.75
            && player.playing_rate_js() == 0.75
            && player.snapshot().playing_rate == 0.75
    })
    .await
    .expect("owner publishes 0.75x rate");

    player
        .set_playing_rate(-1.0)
        .expect("admit negative rate for owner clamp");
    wait_until(Duration::from_secs(5), "clamped negative rate", || {
        player.tick_js();
        player.playing_rate() == kithara::play::MIN_SPEED
            && player.playing_rate_js() == kithara::play::MIN_SPEED
            && player.snapshot().playing_rate == kithara::play::MIN_SPEED
    })
    .await
    .expect("owner clamps negative rate to MIN_SPEED");

    player
        .set_playing_rate_js(0.75)
        .expect("admit 0.75x rate via JS setter");
    wait_until(Duration::from_secs(5), "restored 0.75x rate", || {
        player.tick_js();
        player.playing_rate() == 0.75
            && player.playing_rate_js() == 0.75
            && player.snapshot().playing_rate == 0.75
    })
    .await
    .expect("owner publishes 0.75x rate from JS setter");

    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            player.set_playing_rate(bad),
            Err(FfiError::InvalidArgument { .. })
        ));
        assert!(player.set_playing_rate_js(bad).is_err());
        assert_eq!(player.playing_rate(), 0.75);
        assert_eq!(player.playing_rate_js(), 0.75);
        assert_eq!(player.snapshot().playing_rate, 0.75);
    }
    assert!(
        !events
            .lock()
            .iter()
            .any(|event| matches!(event, FfiPlayerEvent::Error { .. })),
        "unexpected error events: {:?}",
        *events.lock()
    );
}

#[wasm_bindgen_test]
async fn surface_rejected_insert_releases_its_object_and_keeps_owner_membership() {
    let (player, url, _) = surface_ids_fixture().await;
    let player = Arc::new(player);
    let anchor = player.items().pop().expect("confirmed anchor");
    let anchor_id = anchor.queue_id();
    let candidate = caller_item(&url);
    let candidate_ref = Arc::downgrade(&candidate);
    let events = Arc::new(Mutex::new(Vec::new()));
    player.set_observer(Arc::new(Events(Arc::clone(&events))));
    player.remove(&anchor).expect("admit anchor removal");
    player
        .insert(Arc::clone(&candidate), Some(anchor))
        .expect("anchor is still in the published snapshot");
    assert_eq!(
        player.item_count(),
        1,
        "queued work must not rewrite membership"
    );
    drop(candidate);
    assert!(
        candidate_ref.upgrade().is_some(),
        "pending admission retains its object"
    );
    let expected = QueueError::UnknownTrackId(anchor_id).to_string();
    wait_until(Duration::from_secs(5), "rejected insertion custody", || {
        player.tick_js();
        player.item_count() == 0
            && candidate_ref.upgrade().is_none()
            && events.lock().iter().any(|event| {
                matches!(event,
                FfiPlayerEvent::Error { error } if error == &expected)
            })
    })
    .await
    .expect("owner refusal releases the preregistered object");
    assert!(player.items().is_empty());
    assert!(player.current_item().is_none());
}

#[wasm_bindgen_test]
async fn surface_replacement_keeps_its_object_until_published_removal() {
    let (player, url, _) = surface_ids_fixture().await;
    let player = Arc::new(player);
    let item = caller_item(&url);
    let id = item.queue_id();
    let item_ref = Arc::downgrade(&item);
    player.replace_item(0, item).expect("admit replacement");
    wait_until(Duration::from_secs(5), "replacement publication", || {
        player.tick_js();
        let items = player.items();
        items.len() == 1 && items[0].queue_id() == id
    })
    .await
    .expect("replacement remains registered after owner admission");
    assert!(item_ref.upgrade().is_some());
    player.remove_all_items();
    wait_until(Duration::from_secs(5), "replacement object removal", || {
        player.tick_js();
        player.item_count() == 0 && item_ref.upgrade().is_none()
    })
    .await
    .expect("published removal releases the replacement object");
}

fn keys(value: &JsValue) -> Vec<String> {
    let mut keys = Reflect::own_keys(value)
        .expect("wire keys")
        .iter()
        .map(|key| key.as_string().expect("string key"))
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys
}

#[wasm_bindgen_test]
fn stretch_backend_event_preserves_kind_and_backend() {
    let encoded = encode::encode(&FfiPlayerEvent::DjStretchBackendChanged {
        kind: FfiStretchBackendKind::Bungee,
    });

    let kind = Reflect::get(&encoded, &JsValue::from_str("kind"))
        .expect("event kind")
        .as_string();
    let backend = Reflect::get(&encoded, &JsValue::from_str("backend"))
        .expect("backend payload")
        .as_string();

    assert_eq!(kind.as_deref(), Some("DjStretchBackendChanged"));
    assert_eq!(backend.as_deref(), Some("Bungee"));
    assert!(matches!(
        decode::decode(&encoded),
        Some(FfiPlayerEvent::DjStretchBackendChanged {
            kind: FfiStretchBackendKind::Bungee
        })
    ));

    let tempo = encode::encode(&FfiPlayerEvent::SessionTempoChanged {
        beats_per_minute: 128.5,
    });
    assert!(matches!(
        decode::decode(&tempo),
        Some(FfiPlayerEvent::SessionTempoChanged {
            beats_per_minute
        }) if (beats_per_minute - 128.5).abs() < f64::EPSILON
    ));

    let sync_state = types::FfiSyncSnapshot {
        requested: true,
        key_lock: Some(true),
        tracks: vec![types::FfiTrackSync {
            item: TrackId(MAX_SAFE_INTEGER),
            status: types::FfiSyncStatus::WaitingForGrid,
            reason: Some("loading".to_owned()),
        }],
    };
    let encoded_sync = encode::encode(&FfiPlayerEvent::SynchronizationChanged {
        state: sync_state.clone(),
    });
    assert!(matches!(
        decode::decode(&encoded_sync),
        Some(FfiPlayerEvent::SynchronizationChanged { state }) if state == sync_state
    ));
}

#[wasm_bindgen_test]
fn track_status_schema_preserves_max_safe_item_id() {
    let encoded = encode::encode(&FfiPlayerEvent::TrackStatusChanged {
        item_id: TrackId(MAX_SAFE_INTEGER),
        status: FfiTrackStatus::Loaded,
    });

    assert_eq!(keys(&encoded), ["item_id", "kind", "status"]);
    assert_eq!(
        marshal::get_str(&encoded, "kind").as_deref(),
        Some("TrackStatusChanged")
    );
    assert_eq!(
        marshal::get_f64(&encoded, "item_id"),
        Some(MAX_SAFE_INTEGER_F64)
    );
    assert_eq!(marshal::get_f64(&encoded, "status"), Some(3.0));
    assert!(!Reflect::has(&encoded, &JsValue::from_str("reason")).expect("reason presence"));
    assert!(matches!(
        decode::decode(&encoded),
        Some(FfiPlayerEvent::TrackStatusChanged {
            item_id: TrackId(MAX_SAFE_INTEGER),
            status: FfiTrackStatus::Loaded
        })
    ));
}

#[wasm_bindgen_test]
fn drm_key_schema_omits_absent_optional_fields() {
    let encoded = encode_item::encode_item_event(&FfiItemEvent::DrmKeyAcquired {
        key_host: None,
        source: FfiKeySource::DiskCache,
        bytes: MAX_SAFE_INTEGER,
        latency_ms: None,
    });

    assert_eq!(keys(&encoded), ["bytes", "kind", "source"]);
    assert_eq!(
        marshal::get_str(&encoded, "kind").as_deref(),
        Some("DrmKeyAcquired")
    );
    assert_eq!(
        marshal::get_str(&encoded, "source").as_deref(),
        Some("DiskCache")
    );
    assert_eq!(
        marshal::get_f64(&encoded, "bytes"),
        Some(MAX_SAFE_INTEGER_F64)
    );
    assert!(!Reflect::has(&encoded, &JsValue::from_str("key_host")).expect("key host presence"));
    assert!(!Reflect::has(&encoded, &JsValue::from_str("latency_ms")).expect("latency presence"));
    assert!(matches!(
        decode_item::decode_item_event(&encoded),
        Some(FfiItemEvent::DrmKeyAcquired {
            key_host: None,
            source: FfiKeySource::DiskCache,
            bytes: MAX_SAFE_INTEGER,
            latency_ms: None
        })
    ));
}

#[wasm_bindgen_test]
fn track_failure_preserves_kind_offset_and_epoch() {
    let cases = [
        (
            FfiTrackFailureKind::Decode {
                kind: FfiDecodeErrorKind::Io,
            },
            "Decode",
            Some("Io"),
            None,
        ),
        (
            FfiTrackFailureKind::Decode {
                kind: FfiDecodeErrorKind::InvalidData,
            },
            "Decode",
            Some("InvalidData"),
            None,
        ),
        (
            FfiTrackFailureKind::RecreateFailed {
                offset: MAX_SAFE_INTEGER,
            },
            "RecreateFailed",
            None,
            Some(MAX_SAFE_INTEGER_F64),
        ),
        (
            FfiTrackFailureKind::SourceCancelled,
            "SourceCancelled",
            None,
            None,
        ),
        (
            FfiTrackFailureKind::ChannelClosed,
            "ChannelClosed",
            None,
            None,
        ),
        (FfiTrackFailureKind::Render, "Render", None, None),
    ];

    for (reason, reason_name, decode_kind, offset) in cases {
        let encoded = encode_item::encode_item_event(&FfiItemEvent::TrackFailed {
            reason: reason.clone(),
        });

        assert_eq!(
            marshal::get_str(&encoded, "kind").as_deref(),
            Some("TrackFailed")
        );
        assert_eq!(
            marshal::get_str(&encoded, "reason").as_deref(),
            Some(reason_name)
        );
        assert_eq!(
            marshal::get_str(&encoded, "decode_kind").as_deref(),
            decode_kind
        );
        assert_eq!(marshal::get_f64(&encoded, "offset"), offset);
        assert!(!Reflect::has(&encoded, &JsValue::from_str("epoch")).expect("epoch presence"));
        assert!(matches!(
            decode_item::decode_item_event(&encoded),
            Some(FfiItemEvent::TrackFailed {
                reason: decoded_reason,
            }) if decoded_reason == reason
        ));
    }
}

macro_rules! roundtrip {
    (
        $encode_fn:path,
        $decode_fn:path,
        $mk:expr,
        $extract:expr,
        $kind:literal,
        $field:literal,
        [ $(($variant:expr, $lit:literal)),+ $(,)? ]
    ) => {{
        $({
            let encoded = $encode_fn(&$mk($variant));
            assert_eq!(
                marshal::get_str(&encoded, "kind").as_deref(),
                Some($kind),
                "kind mismatch for {}",
                $lit
            );
            assert_eq!(
                marshal::get_str(&encoded, $field).as_deref(),
                Some($lit),
                "{} mismatch for {}",
                $field,
                $lit
            );
            let decoded = $decode_fn(&encoded).expect("decode event");
            assert_eq!($extract(decoded), $variant, "roundtrip mismatch for {}", $lit);
        })+
    }};
}

macro_rules! required_fallback {
    (
        $encode_fn:path, $decode_fn:path, $base:expr, $extract:expr, $fallback:expr, $field:literal
    ) => {{
        {
            let obj = $encode_fn(&$base);
            let _ = Reflect::set(
                &obj,
                &JsValue::from_str($field),
                &JsValue::from_str("__no_such_variant__"),
            );
            assert_eq!($extract($decode_fn(&obj).expect("decode")), $fallback);
        }
        {
            let obj = $encode_fn(&$base);
            let _ = Reflect::delete_property(&obj, &JsValue::from_str($field));
            assert_eq!($extract($decode_fn(&obj).expect("decode")), $fallback);
        }
        {
            let obj = $encode_fn(&$base);
            let _ = Reflect::set(&obj, &JsValue::from_str($field), &JsValue::from_f64(3.0));
            assert_eq!($extract($decode_fn(&obj).expect("decode")), $fallback);
        }
    }};
}

macro_rules! optional_enum {
    ($mk_some:expr, $mk_none:expr, $field:literal, $extract:expr, $some_unknown:expr) => {{
        {
            let obj = encode_item::encode_item_event(&$mk_some);
            let _ = Reflect::set(
                &obj,
                &JsValue::from_str($field),
                &JsValue::from_str("__no_such_variant__"),
            );
            assert_eq!(
                $extract(decode_item::decode_item_event(&obj).expect("decode")),
                $some_unknown
            );
        }
        {
            let obj = encode_item::encode_item_event(&$mk_some);
            let _ = Reflect::set(&obj, &JsValue::from_str($field), &JsValue::NULL);
            assert_eq!(
                $extract(decode_item::decode_item_event(&obj).expect("decode")),
                None
            );
        }
        {
            let obj = encode_item::encode_item_event(&$mk_some);
            let _ = Reflect::set(&obj, &JsValue::from_str($field), &JsValue::from_f64(3.0));
            assert_eq!(
                $extract(decode_item::decode_item_event(&obj).expect("decode")),
                None
            );
        }
        {
            let obj = encode_item::encode_item_event(&$mk_some);
            let _ = Reflect::delete_property(&obj, &JsValue::from_str($field));
            assert_eq!(
                $extract(decode_item::decode_item_event(&obj).expect("decode")),
                None
            );
        }
        {
            let obj = encode_item::encode_item_event(&$mk_none);
            assert!(
                !Reflect::has(&obj, &JsValue::from_str($field)).expect("property presence"),
                "encoder must omit {} when None",
                $field
            );
        }
    }};
}

#[wasm_bindgen_test]
fn player_string_enums_roundtrip_and_decoder_fallback() {
    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::ActionAtItemEndChanged { action: v },
        |d| match d {
            types::FfiPlayerEvent::ActionAtItemEndChanged { action } => action,
            _ => panic!("unexpected player event"),
        },
        "ActionAtItemEndChanged",
        "action",
        [
            (types::FfiActionAtItemEnd::Advance, "Advance"),
            (types::FfiActionAtItemEnd::Pause, "Pause"),
            (types::FfiActionAtItemEnd::None, "None"),
            (types::FfiActionAtItemEnd::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::ActionAtItemEndChanged {
            action: types::FfiActionAtItemEnd::Advance
        },
        |d| match d {
            types::FfiPlayerEvent::ActionAtItemEndChanged { action } => action,
            _ => panic!("unexpected player event"),
        },
        types::FfiActionAtItemEnd::Unknown,
        "action"
    );

    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::CurrentItemAdvanced {
            item_id: None,
            reason: v
        },
        |d| match d {
            types::FfiPlayerEvent::CurrentItemAdvanced { reason, .. } => reason,
            _ => panic!("unexpected player event"),
        },
        "CurrentItemAdvanced",
        "reason",
        [
            (types::FfiAdvanceReason::InitialLoad, "InitialLoad"),
            (types::FfiAdvanceReason::NaturalEof, "NaturalEof"),
            (types::FfiAdvanceReason::CrossfadePreArm, "CrossfadePreArm"),
            (types::FfiAdvanceReason::UserSelect, "UserSelect"),
            (types::FfiAdvanceReason::UserNext, "UserNext"),
            (types::FfiAdvanceReason::UserPrev, "UserPrev"),
            (types::FfiAdvanceReason::TrackFailed, "TrackFailed"),
            (types::FfiAdvanceReason::RemovedCurrent, "RemovedCurrent"),
            (types::FfiAdvanceReason::Repeat, "Repeat"),
            (types::FfiAdvanceReason::Cancelled, "Cancelled"),
            (types::FfiAdvanceReason::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::CurrentItemAdvanced {
            item_id: None,
            reason: types::FfiAdvanceReason::UserNext,
        },
        |d| match d {
            types::FfiPlayerEvent::CurrentItemAdvanced { reason, .. } => reason,
            _ => panic!("unexpected player event"),
        },
        types::FfiAdvanceReason::Unknown,
        "reason"
    );

    let crossfade_base = |curve| types::FfiCrossfadeSettings {
        duration: types::FfiCrossfadeLength::Seconds(4.0),
        curve,
        depth: 0.5,
        position: 0.0,
    };
    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::CrossfadeSettingsChanged {
            settings: crossfade_base(v)
        },
        |d| match d {
            types::FfiPlayerEvent::CrossfadeSettingsChanged { settings } => settings.curve,
            _ => panic!("unexpected player event"),
        },
        "CrossfadeSettingsChanged",
        "curve",
        [
            (types::FfiCrossfadeCurve::Linear, "Linear"),
            (types::FfiCrossfadeCurve::EqualPower, "EqualPower"),
            (types::FfiCrossfadeCurve::Unknown, "Unknown"),
        ]
    );
    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::CrossfadeStarted {
            settings: crossfade_base(v)
        },
        |d| match d {
            types::FfiPlayerEvent::CrossfadeStarted { settings } => settings.curve,
            _ => panic!("unexpected player event"),
        },
        "CrossfadeStarted",
        "curve",
        [
            (types::FfiCrossfadeCurve::Linear, "Linear"),
            (types::FfiCrossfadeCurve::EqualPower, "EqualPower"),
            (types::FfiCrossfadeCurve::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::CrossfadeSettingsChanged {
            settings: crossfade_base(types::FfiCrossfadeCurve::Linear)
        },
        |d| match d {
            types::FfiPlayerEvent::CrossfadeSettingsChanged { settings } => settings.curve,
            _ => panic!("unexpected player event"),
        },
        types::FfiCrossfadeCurve::Unknown,
        "curve"
    );

    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::AssetEvicted {
            asset_root: "root".to_owned(),
            reason: v
        },
        |d| match d {
            types::FfiPlayerEvent::AssetEvicted { reason, .. } => reason,
            _ => panic!("unexpected player event"),
        },
        "AssetEvicted",
        "reason",
        [
            (types::FfiEvictReason::QuotaBytes, "QuotaBytes"),
            (types::FfiEvictReason::QuotaAssets, "QuotaAssets"),
            (types::FfiEvictReason::Displaced, "Displaced"),
            (types::FfiEvictReason::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::AssetEvicted {
            asset_root: "root".to_owned(),
            reason: types::FfiEvictReason::QuotaBytes
        },
        |d| match d {
            types::FfiPlayerEvent::AssetEvicted { reason, .. } => reason,
            _ => panic!("unexpected player event"),
        },
        types::FfiEvictReason::Unknown,
        "reason"
    );

    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::PlaybackOrderChanged { order: v },
        |d| match d {
            types::FfiPlayerEvent::PlaybackOrderChanged { order } => order,
            _ => panic!("unexpected player event"),
        },
        "PlaybackOrderChanged",
        "order",
        [
            (types::FfiPlaybackOrder::Sequential, "Sequential"),
            (types::FfiPlaybackOrder::Shuffle, "Shuffle"),
            (types::FfiPlaybackOrder::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::PlaybackOrderChanged {
            order: types::FfiPlaybackOrder::Shuffle
        },
        |d| match d {
            types::FfiPlayerEvent::PlaybackOrderChanged { order } => order,
            _ => panic!("unexpected player event"),
        },
        types::FfiPlaybackOrder::Unknown,
        "order"
    );

    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::RepeatModeChanged { mode: v },
        |d| match d {
            types::FfiPlayerEvent::RepeatModeChanged { mode } => mode,
            _ => panic!("unexpected player event"),
        },
        "RepeatModeChanged",
        "mode",
        [
            (types::FfiRepeatMode::Off, "Off"),
            (types::FfiRepeatMode::One, "One"),
            (types::FfiRepeatMode::All, "All"),
            (types::FfiRepeatMode::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::RepeatModeChanged {
            mode: types::FfiRepeatMode::All
        },
        |d| match d {
            types::FfiPlayerEvent::RepeatModeChanged { mode } => mode,
            _ => panic!("unexpected player event"),
        },
        types::FfiRepeatMode::Unknown,
        "mode"
    );

    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::AudioRouteChanged { reason: v },
        |d| match d {
            types::FfiPlayerEvent::AudioRouteChanged { reason } => reason,
            _ => panic!("unexpected player event"),
        },
        "AudioRouteChanged",
        "reason",
        [
            (
                types::FfiRouteChangeReason::NewDeviceAvailable,
                "NewDeviceAvailable"
            ),
            (
                types::FfiRouteChangeReason::OldDeviceUnavailable,
                "OldDeviceUnavailable"
            ),
            (
                types::FfiRouteChangeReason::CategoryChange,
                "CategoryChange"
            ),
            (types::FfiRouteChangeReason::Override, "Override"),
            (types::FfiRouteChangeReason::WakeFromSleep, "WakeFromSleep"),
            (
                types::FfiRouteChangeReason::NoSuitableRouteForCategory,
                "NoSuitableRouteForCategory"
            ),
            (
                types::FfiRouteChangeReason::RouteConfigurationChange,
                "RouteConfigurationChange"
            ),
            (types::FfiRouteChangeReason::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::AudioRouteChanged {
            reason: types::FfiRouteChangeReason::Override
        },
        |d| match d {
            types::FfiPlayerEvent::AudioRouteChanged { reason } => reason,
            _ => panic!("unexpected player event"),
        },
        types::FfiRouteChangeReason::Unknown,
        "reason"
    );

    roundtrip!(
        encode::encode,
        decode::decode,
        |v| types::FfiPlayerEvent::DjStretchBackendChanged { kind: v },
        |d| match d {
            types::FfiPlayerEvent::DjStretchBackendChanged { kind } => kind,
            _ => panic!("unexpected player event"),
        },
        "DjStretchBackendChanged",
        "kind",
        [
            (types::FfiStretchBackendKind::Signalsmith, "Signalsmith"),
            (types::FfiStretchBackendKind::Bungee, "Bungee"),
            (types::FfiStretchBackendKind::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode::encode,
        decode::decode,
        types::FfiPlayerEvent::DjStretchBackendChanged {
            kind: types::FfiStretchBackendKind::Bungee
        },
        |d| match d {
            types::FfiPlayerEvent::DjStretchBackendChanged { kind } => kind,
            _ => panic!("unexpected player event"),
        },
        types::FfiStretchBackendKind::Unknown,
        "kind"
    );

    // SyncStatus lives inside tracks[].status, so it round-trips and falls back
    // through the snapshot's nested entries rather than a top-level field.
    for (variant, lit) in [
        (types::FfiSyncStatus::Off, "Off"),
        (types::FfiSyncStatus::On, "On"),
        (types::FfiSyncStatus::WaitingForGrid, "WaitingForGrid"),
        (types::FfiSyncStatus::Unsyncable, "Unsyncable"),
        (types::FfiSyncStatus::Correcting, "Correcting"),
    ] {
        let event = types::FfiPlayerEvent::SynchronizationChanged {
            state: types::FfiSyncSnapshot {
                requested: true,
                key_lock: None,
                tracks: vec![types::FfiTrackSync {
                    item: TrackId(1),
                    status: variant,
                    reason: None,
                }],
            },
        };
        let encoded = encode::encode(&event);
        let tracks = Reflect::get(&encoded, &JsValue::from_str("tracks"))
            .expect("tracks field")
            .dyn_into::<Array>()
            .expect("tracks array");
        assert_eq!(
            marshal::get_str(&tracks.get(0), "status").as_deref(),
            Some(lit),
            "status literal for {}",
            lit
        );
        let decoded = match decode::decode(&encoded).expect("decode sync") {
            types::FfiPlayerEvent::SynchronizationChanged { state } => state,
            _ => panic!("expected SynchronizationChanged"),
        };
        assert_eq!(decoded.tracks[0].status, variant);
    }

    let sync_base = types::FfiPlayerEvent::SynchronizationChanged {
        state: types::FfiSyncSnapshot {
            requested: true,
            key_lock: None,
            tracks: vec![types::FfiTrackSync {
                item: TrackId(1),
                status: types::FfiSyncStatus::On,
                reason: None,
            }],
        },
    };
    let sync_entry = |obj: &JsValue| {
        Reflect::get(obj, &JsValue::from_str("tracks"))
            .expect("tracks field")
            .dyn_into::<Array>()
            .expect("tracks array")
            .get(0)
    };
    {
        let obj = encode::encode(&sync_base);
        let _ = Reflect::set(
            &sync_entry(&obj),
            &JsValue::from_str("status"),
            &JsValue::from_str("__no_such_status__"),
        );
        let decoded = match decode::decode(&obj).expect("decode unknown status") {
            types::FfiPlayerEvent::SynchronizationChanged { state } => state,
            _ => panic!("expected SynchronizationChanged"),
        };
        assert_eq!(decoded.tracks[0].status, types::FfiSyncStatus::Off);
    }
    {
        let obj = encode::encode(&sync_base);
        let _ = Reflect::delete_property(&sync_entry(&obj), &JsValue::from_str("status"));
        let decoded = match decode::decode(&obj).expect("decode absent status") {
            types::FfiPlayerEvent::SynchronizationChanged { state } => state,
            _ => panic!("expected SynchronizationChanged"),
        };
        assert_eq!(decoded.tracks[0].status, types::FfiSyncStatus::Off);
    }
    {
        let obj = encode::encode(&sync_base);
        let _ = Reflect::set(
            &sync_entry(&obj),
            &JsValue::from_str("status"),
            &JsValue::from_f64(3.0),
        );
        let decoded = match decode::decode(&obj).expect("decode wrong-type status") {
            types::FfiPlayerEvent::SynchronizationChanged { state } => state,
            _ => panic!("expected SynchronizationChanged"),
        };
        assert_eq!(decoded.tracks[0].status, types::FfiSyncStatus::Off);
    }
}

#[wasm_bindgen_test]
fn item_string_enums_roundtrip_and_decoder_fallback() {
    let decoder_changed = |backend, cause, codec, container| types::FfiItemEvent::DecoderChanged {
        backend,
        codec,
        container,
        sample_rate: 44100,
        channels: 2,
        bit_depth: None,
        bitrate: None,
        cause,
        variant: None,
        base_offset: 0,
        duration_seconds: None,
        gapless_leading: 0,
        gapless_trailing: 0,
        has_gapless: false,
    };
    let decode_error = |class, kind, codec| types::FfiItemEvent::DecodeError {
        class,
        kind,
        codec,
        detail: String::new(),
    };

    // DecoderBackend (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| decoder_changed(v, types::FfiDecoderChangeCause::Initial, None, None),
        |d| match d {
            types::FfiItemEvent::DecoderChanged { backend, .. } => backend,
            _ => panic!("unexpected item event"),
        },
        "DecoderChanged",
        "backend",
        [
            (types::FfiDecoderBackend::Symphonia, "Symphonia"),
            (types::FfiDecoderBackend::Apple, "Apple"),
            (types::FfiDecoderBackend::Android, "Android"),
            (types::FfiDecoderBackend::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            None,
            None
        ),
        |d| match d {
            types::FfiItemEvent::DecoderChanged { backend, .. } => backend,
            _ => panic!("unexpected item event"),
        },
        types::FfiDecoderBackend::Unknown,
        "backend"
    );

    // DecoderChangeCause (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| decoder_changed(types::FfiDecoderBackend::Symphonia, v, None, None),
        |d| match d {
            types::FfiItemEvent::DecoderChanged { cause, .. } => cause,
            _ => panic!("unexpected item event"),
        },
        "DecoderChanged",
        "cause",
        [
            (types::FfiDecoderChangeCause::Initial, "Initial"),
            (types::FfiDecoderChangeCause::VariantSwitch, "VariantSwitch"),
            (
                types::FfiDecoderChangeCause::FormatBoundary,
                "FormatBoundary"
            ),
            (
                types::FfiDecoderChangeCause::HostRateChange,
                "HostRateChange"
            ),
            (types::FfiDecoderChangeCause::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            None,
            None
        ),
        |d| match d {
            types::FfiItemEvent::DecoderChanged { cause, .. } => cause,
            _ => panic!("unexpected item event"),
        },
        types::FfiDecoderChangeCause::Unknown,
        "cause"
    );

    // AudioCodecKind (optional `codec`).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            Some(v),
            None
        ),
        |d| match d {
            types::FfiItemEvent::DecoderChanged { codec, .. } => codec,
            _ => panic!("unexpected item event"),
        },
        "DecoderChanged",
        "codec",
        [
            (types::FfiAudioCodecKind::AacLc, "AacLc"),
            (types::FfiAudioCodecKind::AacHe, "AacHe"),
            (types::FfiAudioCodecKind::AacHeV2, "AacHeV2"),
            (types::FfiAudioCodecKind::Mp3, "Mp3"),
            (types::FfiAudioCodecKind::Flac, "Flac"),
            (types::FfiAudioCodecKind::Vorbis, "Vorbis"),
            (types::FfiAudioCodecKind::Opus, "Opus"),
            (types::FfiAudioCodecKind::Alac, "Alac"),
            (types::FfiAudioCodecKind::Pcm, "Pcm"),
            (types::FfiAudioCodecKind::Adpcm, "Adpcm"),
            (types::FfiAudioCodecKind::Ape, "Ape"),
            (types::FfiAudioCodecKind::Unknown, "Unknown"),
        ]
    );
    optional_enum!(
        decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            Some(types::FfiAudioCodecKind::AacLc),
            None
        ),
        decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            None,
            None
        ),
        "codec",
        |d| match d {
            types::FfiItemEvent::DecoderChanged { codec, .. } => codec,
            _ => panic!("unexpected item event"),
        },
        Some(types::FfiAudioCodecKind::Unknown)
    );

    // ContainerKind (optional `container`).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            None,
            Some(v)
        ),
        |d| match d {
            types::FfiItemEvent::DecoderChanged { container, .. } => container,
            _ => panic!("unexpected item event"),
        },
        "DecoderChanged",
        "container",
        [
            (types::FfiContainerKind::Mp4, "Mp4"),
            (types::FfiContainerKind::Fmp4, "Fmp4"),
            (types::FfiContainerKind::MpegTs, "MpegTs"),
            (types::FfiContainerKind::MpegAudio, "MpegAudio"),
            (types::FfiContainerKind::Adts, "Adts"),
            (types::FfiContainerKind::Flac, "Flac"),
            (types::FfiContainerKind::Wav, "Wav"),
            (types::FfiContainerKind::Ogg, "Ogg"),
            (types::FfiContainerKind::Caf, "Caf"),
            (types::FfiContainerKind::Mkv, "Mkv"),
            (types::FfiContainerKind::Aiff, "Aiff"),
            (types::FfiContainerKind::Ape, "Ape"),
            (types::FfiContainerKind::Unknown, "Unknown"),
        ]
    );
    optional_enum!(
        decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            None,
            Some(types::FfiContainerKind::Mp4)
        ),
        decoder_changed(
            types::FfiDecoderBackend::Symphonia,
            types::FfiDecoderChangeCause::Initial,
            None,
            None
        ),
        "container",
        |d| match d {
            types::FfiItemEvent::DecoderChanged { container, .. } => container,
            _ => panic!("unexpected item event"),
        },
        Some(types::FfiContainerKind::Unknown)
    );

    // DecodeErrorClass (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| decode_error(v, types::FfiDecodeErrorKind::Io, None),
        |d| match d {
            types::FfiItemEvent::DecodeError { class, .. } => class,
            _ => panic!("unexpected item event"),
        },
        "DecodeError",
        "class",
        [
            (types::FfiDecodeErrorClass::Interrupted, "Interrupted"),
            (types::FfiDecodeErrorClass::VariantChange, "VariantChange"),
            (types::FfiDecodeErrorClass::Other, "Other"),
            (types::FfiDecodeErrorClass::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        decode_error(
            types::FfiDecodeErrorClass::Other,
            types::FfiDecodeErrorKind::Io,
            None
        ),
        |d| match d {
            types::FfiItemEvent::DecodeError { class, .. } => class,
            _ => panic!("unexpected item event"),
        },
        types::FfiDecodeErrorClass::Unknown,
        "class"
    );

    // DecodeErrorKind (required, `decode_kind` field).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| decode_error(types::FfiDecodeErrorClass::Other, v, None),
        |d| match d {
            types::FfiItemEvent::DecodeError { kind, .. } => kind,
            _ => panic!("unexpected item event"),
        },
        "DecodeError",
        "decode_kind",
        [
            (types::FfiDecodeErrorKind::Io, "Io"),
            (
                types::FfiDecodeErrorKind::UnsupportedCodec,
                "UnsupportedCodec"
            ),
            (
                types::FfiDecodeErrorKind::UnsupportedContainer,
                "UnsupportedContainer"
            ),
            (types::FfiDecodeErrorKind::InvalidData, "InvalidData"),
            (types::FfiDecodeErrorKind::SeekFailed, "SeekFailed"),
            (types::FfiDecodeErrorKind::SeekOutOfRange, "SeekOutOfRange"),
            (types::FfiDecodeErrorKind::Parse, "Parse"),
            (types::FfiDecodeErrorKind::ProbeFailed, "ProbeFailed"),
            (
                types::FfiDecodeErrorKind::BackendUnavailable,
                "BackendUnavailable"
            ),
            (
                types::FfiDecodeErrorKind::InvalidSampleRate,
                "InvalidSampleRate"
            ),
            (types::FfiDecodeErrorKind::BackendStatus, "BackendStatus"),
            (types::FfiDecodeErrorKind::Interrupted, "Interrupted"),
            (types::FfiDecodeErrorKind::Backend, "Backend"),
            (types::FfiDecodeErrorKind::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        decode_error(
            types::FfiDecodeErrorClass::Other,
            types::FfiDecodeErrorKind::Io,
            None
        ),
        |d| match d {
            types::FfiItemEvent::DecodeError { kind, .. } => kind,
            _ => panic!("unexpected item event"),
        },
        types::FfiDecodeErrorKind::Unknown,
        "decode_kind"
    );

    // FrameDomain (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| types::FfiItemEvent::GaplessResolved {
            leading_frames: 0,
            trailing_frames: 0,
            domain: v,
            codec: None,
            sample_rate: 44100,
        },
        |d| match d {
            types::FfiItemEvent::GaplessResolved { domain, .. } => domain,
            _ => panic!("unexpected item event"),
        },
        "GaplessResolved",
        "domain",
        [
            (types::FfiFrameDomain::Source, "Source"),
            (types::FfiFrameDomain::Output, "Output"),
            (types::FfiFrameDomain::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        types::FfiItemEvent::GaplessResolved {
            leading_frames: 0,
            trailing_frames: 0,
            domain: types::FfiFrameDomain::Source,
            codec: None,
            sample_rate: 44100,
        },
        |d| match d {
            types::FfiItemEvent::GaplessResolved { domain, .. } => domain,
            _ => panic!("unexpected item event"),
        },
        types::FfiFrameDomain::Unknown,
        "domain"
    );

    // ResamplerKind (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| types::FfiItemEvent::ResamplerConfigured {
            backend: v,
            input_rate: 44100,
            output_rate: 48000,
            channels: 2,
            bypassed: false,
        },
        |d| match d {
            types::FfiItemEvent::ResamplerConfigured { backend, .. } => backend,
            _ => panic!("unexpected item event"),
        },
        "ResamplerConfigured",
        "backend",
        [
            (types::FfiResamplerKind::Rubato, "Rubato"),
            (types::FfiResamplerKind::Apple, "Apple"),
            (types::FfiResamplerKind::Glide, "Glide"),
            (types::FfiResamplerKind::None, "None"),
            (types::FfiResamplerKind::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        types::FfiItemEvent::ResamplerConfigured {
            backend: types::FfiResamplerKind::Rubato,
            input_rate: 44100,
            output_rate: 48000,
            channels: 2,
            bypassed: false,
        },
        |d| match d {
            types::FfiItemEvent::ResamplerConfigured { backend, .. } => backend,
            _ => panic!("unexpected item event"),
        },
        types::FfiResamplerKind::Unknown,
        "backend"
    );

    // PlaybackResamplerKind (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| types::FfiItemEvent::PlaybackResamplerConfigured {
            backend: v,
            host_sample_rate: 48000,
            source_sample_rate: 44100,
            active: true,
        },
        |d| match d {
            types::FfiItemEvent::PlaybackResamplerConfigured { backend, .. } => backend,
            _ => panic!("unexpected item event"),
        },
        "PlaybackResamplerConfigured",
        "backend",
        [
            (types::FfiPlaybackResamplerKind::Rubato, "Rubato"),
            (types::FfiPlaybackResamplerKind::Glide, "Glide"),
            (types::FfiPlaybackResamplerKind::None, "None"),
            (types::FfiPlaybackResamplerKind::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        types::FfiItemEvent::PlaybackResamplerConfigured {
            backend: types::FfiPlaybackResamplerKind::Rubato,
            host_sample_rate: 48000,
            source_sample_rate: 44100,
            active: true,
        },
        |d| match d {
            types::FfiItemEvent::PlaybackResamplerConfigured { backend, .. } => backend,
            _ => panic!("unexpected item event"),
        },
        types::FfiPlaybackResamplerKind::Unknown,
        "backend"
    );

    // TotalBytesSource (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| types::FfiItemEvent::FileTotalBytesResolved {
            total_bytes: 1024,
            source: v
        },
        |d| match d {
            types::FfiItemEvent::FileTotalBytesResolved { source, .. } => source,
            _ => panic!("unexpected item event"),
        },
        "FileTotalBytesResolved",
        "source",
        [
            (types::FfiTotalBytesSource::CommittedLen, "CommittedLen"),
            (types::FfiTotalBytesSource::ContentLength, "ContentLength"),
            (types::FfiTotalBytesSource::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        types::FfiItemEvent::FileTotalBytesResolved {
            total_bytes: 1024,
            source: types::FfiTotalBytesSource::CommittedLen
        },
        |d| match d {
            types::FfiItemEvent::FileTotalBytesResolved { source, .. } => source,
            _ => panic!("unexpected item event"),
        },
        types::FfiTotalBytesSource::Unknown,
        "source"
    );

    // KeyFailureStage (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| types::FfiItemEvent::DrmKeyFetchFailed {
            key_host: None,
            stage: v,
            detail: String::new(),
        },
        |d| match d {
            types::FfiItemEvent::DrmKeyFetchFailed { stage, .. } => stage,
            _ => panic!("unexpected item event"),
        },
        "DrmKeyFetchFailed",
        "stage",
        [
            (types::FfiKeyFailureStage::Network, "Network"),
            (types::FfiKeyFailureStage::BodyCollect, "BodyCollect"),
            (types::FfiKeyFailureStage::Processor, "Processor"),
            (types::FfiKeyFailureStage::Missing, "Missing"),
            (types::FfiKeyFailureStage::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        types::FfiItemEvent::DrmKeyFetchFailed {
            key_host: None,
            stage: types::FfiKeyFailureStage::Network,
            detail: String::new(),
        },
        |d| match d {
            types::FfiItemEvent::DrmKeyFetchFailed { stage, .. } => stage,
            _ => panic!("unexpected item event"),
        },
        types::FfiKeyFailureStage::Unknown,
        "stage"
    );

    // KeySource (required).
    roundtrip!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        |v| types::FfiItemEvent::DrmKeyAcquired {
            key_host: None,
            source: v,
            bytes: 1024,
            latency_ms: None,
        },
        |d| match d {
            types::FfiItemEvent::DrmKeyAcquired { source, .. } => source,
            _ => panic!("unexpected item event"),
        },
        "DrmKeyAcquired",
        "source",
        [
            (types::FfiKeySource::Network, "Network"),
            (types::FfiKeySource::DiskCache, "DiskCache"),
            (types::FfiKeySource::MemCache, "MemCache"),
            (types::FfiKeySource::Unknown, "Unknown"),
        ]
    );
    required_fallback!(
        encode_item::encode_item_event,
        decode_item::decode_item_event,
        types::FfiItemEvent::DrmKeyAcquired {
            key_host: None,
            source: types::FfiKeySource::Network,
            bytes: 1024,
            latency_ms: None,
        },
        |d| match d {
            types::FfiItemEvent::DrmKeyAcquired { source, .. } => source,
            _ => panic!("unexpected item event"),
        },
        types::FfiKeySource::Unknown,
        "source"
    );

    // CancelReason (manual, non-macro): positive round-trip.
    for (variant, lit) in [
        (types::FfiCancelReason::EpochCancel, "EpochCancel"),
        (types::FfiCancelReason::PeerCancel, "PeerCancel"),
        (
            types::FfiCancelReason::DownloaderShutdown,
            "DownloaderShutdown",
        ),
        (types::FfiCancelReason::BeforeStart, "BeforeStart"),
    ] {
        let event = types::FfiItemEvent::DownloadCancelled {
            request_id: 1,
            reason: variant,
            bytes_transferred: 0,
        };
        let encoded = encode_item::encode_item_event(&event);
        assert_eq!(
            marshal::get_str(&encoded, "kind").as_deref(),
            Some("DownloadCancelled")
        );
        assert_eq!(marshal::get_str(&encoded, "reason").as_deref(), Some(lit));
        let decoded = decode_item::decode_item_event(&encoded).expect("decode cancel");
        assert!(
            matches!(decoded, types::FfiItemEvent::DownloadCancelled { reason: r, .. } if r == variant),
            "cancel roundtrip mismatch for {}",
            lit
        );
    }

    // CancelReason: unknown / absent / wrong-type drops the whole event.
    let cancel_base = types::FfiItemEvent::DownloadCancelled {
        request_id: 1,
        reason: types::FfiCancelReason::EpochCancel,
        bytes_transferred: 0,
    };
    {
        let obj = encode_item::encode_item_event(&cancel_base);
        let _ = Reflect::set(
            &obj,
            &JsValue::from_str("reason"),
            &JsValue::from_str("__no_such_reason__"),
        );
        assert!(
            decode_item::decode_item_event(&obj).is_none(),
            "unknown cancel reason drops the whole event"
        );
    }
    {
        let obj = encode_item::encode_item_event(&cancel_base);
        let _ = Reflect::delete_property(&obj, &JsValue::from_str("reason"));
        assert!(
            decode_item::decode_item_event(&obj).is_none(),
            "absent cancel reason drops the whole event"
        );
    }
    {
        let obj = encode_item::encode_item_event(&cancel_base);
        let _ = Reflect::set(&obj, &JsValue::from_str("reason"), &JsValue::from_f64(3.0));
        assert!(
            decode_item::decode_item_event(&obj).is_none(),
            "wrong-type cancel reason drops the whole event"
        );
    }

    // Repeated use: FfiDecodeErrorKind also flows through TrackFailed::Decode.
    {
        let event = types::FfiItemEvent::TrackFailed {
            reason: types::FfiTrackFailureKind::Decode {
                kind: types::FfiDecodeErrorKind::Io,
            },
        };
        let encoded = encode_item::encode_item_event(&event);
        assert_eq!(
            marshal::get_str(&encoded, "reason").as_deref(),
            Some("Decode")
        );
        assert_eq!(
            marshal::get_str(&encoded, "decode_kind").as_deref(),
            Some("Io")
        );
        let decoded = decode_item::decode_item_event(&encoded).expect("decode track failed");
        assert!(matches!(
            decoded,
            types::FfiItemEvent::TrackFailed {
                reason: types::FfiTrackFailureKind::Decode {
                    kind: types::FfiDecodeErrorKind::Io
                }
            }
        ));
    }

    // Repeated use: codec/container also flow through FileOpened.
    {
        let event = types::FfiItemEvent::FileOpened {
            codec: Some(types::FfiAudioCodecKind::Flac),
            container: Some(types::FfiContainerKind::Flac),
            total_bytes: None,
            cached: true,
        };
        let encoded = encode_item::encode_item_event(&event);
        assert_eq!(marshal::get_str(&encoded, "codec").as_deref(), Some("Flac"));
        assert_eq!(
            marshal::get_str(&encoded, "container").as_deref(),
            Some("Flac")
        );
        let decoded = decode_item::decode_item_event(&encoded).expect("decode file opened");
        assert!(matches!(
            decoded,
            types::FfiItemEvent::FileOpened {
                codec: Some(types::FfiAudioCodecKind::Flac),
                container: Some(types::FfiContainerKind::Flac),
                ..
            }
        ));
    }
}

#[wasm_bindgen_test]
async fn surface_set_playback_order_js_publishes_shuffle() {
    let player = Arc::new(surface_player());
    let seen = Rc::new(Cell::new(false));
    let observed = Rc::clone(&seen);
    let callback = Closure::wrap(Box::new(move |event: JsValue| {
        if marshal::get_str(&event, "kind").as_deref() == Some("PlaybackOrderChanged")
            && marshal::get_str(&event, "order").as_deref() == Some("Shuffle")
        {
            observed.set(true);
        }
    }) as Box<dyn FnMut(JsValue)>);
    player
        .set_observer_js(callback.as_ref().clone())
        .expect("callable JS observer");
    let command = player.set_playback_order_js("shuffle".to_owned());
    let publication = if command.is_ok() {
        wait_until(Duration::from_secs(5), "shuffle order publication", || {
            player.tick_js();
            player.playback_order_js() == "shuffle" && seen.get()
        })
        .await
    } else {
        Err("shuffle command was refused".to_owned())
    };
    player.set_observer(Arc::new(Events(Arc::new(Mutex::new(Vec::new())))));
    drop(callback);
    assert!(
        command.is_ok(),
        "admit shuffle command: {:?}",
        command.err()
    );
    publication.expect("owner publishes raw JS shuffle event");
    assert_eq!(player.playback_order_js(), "shuffle");
    assert!(seen.get());
}
