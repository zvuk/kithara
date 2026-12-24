#![cfg(target_arch = "wasm32")]

use std::{cell::RefCell, rc::Rc, sync::Once};

use js_sys::{Array, Float32Array, Float64Array, Object, Reflect};
use kithara::{
    platform::{
        sync::{Arc, Notify},
        thread,
        time::{Duration, timeout},
    },
    queue::QueueError,
};
use kithara_ffi::{item::AudioPlayerItem, player::AudioPlayer, types::FfiItemConfig};
use kithara_test_utils::test::OutputStartupProbe;
use wasm_bindgen::{JsCast, JsValue, prelude::Closure};
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};
use web_sys::{BroadcastChannel, MessageEvent};

wasm_bindgen_test_configure!(run_in_browser);

const SERVER_URL: &str = "http://127.0.0.1:3444";
const CLICKS_PATH: &str = "/signal/signal_mp3_clicks126_12s.mp3";
const DEADLINE: Duration = Duration::from_secs(30);

type Events = Rc<RefCell<Vec<JsValue>>>;

struct Observations {
    diagnostics: [BroadcastObservation; 2],
    changed: Rc<Notify>,
}

impl Observations {
    fn new() -> Self {
        Self {
            diagnostics: [
                BroadcastObservation::new("kithara-reply"),
                BroadcastObservation::new("kithara-events"),
            ],
            changed: Rc::new(Notify::new()),
        }
    }

    fn observer(&self) -> (Events, JsValue) {
        let events: Events = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::downgrade(&events);
        let changed = Rc::downgrade(&self.changed);
        let observer = Closure::<dyn FnMut(JsValue)>::new(move |event| {
            if let Some(changed) = changed.upgrade() {
                if let Some(sink) = sink.upgrade() {
                    sink.borrow_mut().push(event);
                }
                changed.notify_one();
            }
        });
        (events, observer.into_js_value())
    }

    async fn until(&self, done: impl Fn() -> bool) -> bool {
        timeout(DEADLINE, async {
            while !done() {
                self.changed.notified().await;
            }
        })
        .await
        .is_ok()
    }
}

struct BroadcastObservation {
    channel: BroadcastChannel,
    _listener: Closure<dyn FnMut(MessageEvent)>,
    messages: Events,
}

impl BroadcastObservation {
    fn new(name: &str) -> Self {
        let channel = BroadcastChannel::new(name).expect("diagnostic channel");
        let messages: Events = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&messages);
        let listener = Closure::wrap(Box::new(move |event: MessageEvent| {
            let data = event.data();
            let summary = Object::new();
            let analysis = get(&data, "scope").as_string().as_deref() == Some("analysis");
            for key in keys(&data) {
                let value = get(&data, &key);
                // Keep analysis array lengths instead of retaining or printing their contents.
                let value =
                    if analysis && matches!(key.as_str(), "waveform" | "beats" | "downbeats") {
                        get(&value, "length")
                    } else {
                        value
                    };
                Reflect::set(&summary, &JsValue::from_str(&key), &value)
                    .expect("diagnostic message field");
            }
            sink.borrow_mut().push(summary.into());
        }) as Box<dyn FnMut(MessageEvent)>);
        channel.set_onmessage(Some(listener.as_ref().unchecked_ref()));
        Self {
            channel,
            _listener: listener,
            messages,
        }
    }

    fn report(&self) -> String {
        let messages = Array::new();
        for message in self.messages.borrow().clone() {
            messages.push(&message);
        }
        js_sys::JSON::stringify(&messages)
            .expect("diagnostic messages serialize")
            .as_string()
            .expect("diagnostic report string")
    }
}

impl Drop for BroadcastObservation {
    fn drop(&mut self) {
        self.channel.set_onmessage(None);
        self.channel.close();
    }
}

fn get(value: &JsValue, key: &str) -> JsValue {
    Reflect::get(value, &JsValue::from_str(key)).expect("analysis field")
}

fn number(value: &JsValue, key: &str) -> f64 {
    get(value, key).as_f64().expect("analysis number field")
}

fn boolean(value: &JsValue, key: &str) -> bool {
    get(value, key).as_bool().expect("analysis boolean field")
}

/// Events detached from the sink.
///
/// This build traps on panic, so a trap leaks every live borrow and every `Rc`
/// on the page. A leaked `Ref` keeps its sink borrowed for the rest of the
/// session, and the next observer push on that sink then panics. Detaching the
/// values first keeps no borrow alive where a trap can occur.
fn detach(events: &Events) -> Vec<JsValue> {
    events.borrow().clone()
}

fn has_track_event(events: &Events, kind: &str, item_id: f64) -> bool {
    detach(events).iter().any(|event| {
        get(event, "kind").as_string().as_deref() == Some(kind)
            && number(event, "item_id") == item_id
    })
}

/// What an unfinished pass published. A deadline shows whether analysis
/// stalled at start or only ran out of budget.
fn progress_report(events: &Events, diagnostics: &[BroadcastObservation; 2]) -> String {
    let received = detach(events);
    let publications = match received.last() {
        Some(last) => format!(
            "{} publication(s), last revision {} over {} source frame(s), settled={}, beatFinal={}",
            received.len(),
            number(last, "revision"),
            number(last, "sourceFrames"),
            boolean(last, "settled"),
            boolean(last, "beatFinal"),
        ),
        None => "no publication at all".to_string(),
    };
    format!(
        "{publications}; kithara-reply={}; kithara-events (analysis arrays are lengths)={}",
        diagnostics[0].report(),
        diagnostics[1].report(),
    )
}

fn revisions(events: &Events) -> Vec<f64> {
    detach(events)
        .iter()
        .map(|event| number(event, "revision"))
        .collect()
}

fn observed_player(observations: &Observations) -> (AudioPlayer, Events, Events) {
    static BINDINGS: Once = Once::new();
    BINDINGS.call_once(|| {
        thread::set_wasm_shim_name("wasm-bindgen-test");
        kithara_ffi::web::bindings::setup().expect("browser bindings initialized");
    });
    let player = AudioPlayer::new_js();
    let (events, observer) = observations.observer();
    player
        .set_analysis_observer_js(observer)
        .expect("analysis observer accepted");
    let (player_events, observer) = observations.observer();
    player
        .set_observer_js(observer)
        .expect("player observer accepted");
    (player, events, player_events)
}

fn clicks_url() -> String {
    format!("{SERVER_URL}{CLICKS_PATH}")
}

#[wasm_bindgen_test]
async fn analysis_observers_ignore_other_players_tracks() {
    let observed = Observations::new();
    let (other, other_events, other_player_events) = observed_player(&observed);
    let (analyzed, events, analyzed_player_events) = observed_player(&observed);
    let other_id = other.append_js(clicks_url()).expect("append other item");
    let analyzed_id = analyzed
        .append_js(clicks_url())
        .expect("append analyzed item");
    assert_ne!(other_id, analyzed_id);
    assert!(
        observed
            .until(|| {
                has_track_event(&other_player_events, "TrackAdded", other_id)
                    && has_track_event(&analyzed_player_events, "TrackAdded", analyzed_id)
            })
            .await,
        "both owners must admit their items; {}",
        progress_report(&events, &observed.diagnostics)
    );
    assert_eq!(other.item_count(), 1);
    assert_eq!(analyzed.item_count(), 1);
    analyzed.analyze_js(analyzed_id).expect("analyze accepted");
    assert!(
        observed
            .until(|| {
                detach(&events)
                    .last()
                    .is_some_and(|event| boolean(event, "settled") && boolean(event, "beatFinal"))
            })
            .await,
        "the analyzed player must publish its result; {}",
        progress_report(&events, &observed.diagnostics)
    );
    assert_decoded_clicks(&events, analyzed_id);
    other.remove_all_items();
    analyzed.remove_all_items();
    assert!(
        observed
            .until(|| {
                has_track_event(&other_player_events, "TrackRemoved", other_id)
                    && has_track_event(&analyzed_player_events, "TrackRemoved", analyzed_id)
            })
            .await,
        "both owners must remove their items"
    );
    assert_eq!(other.item_count(), 0);
    assert_eq!(analyzed.item_count(), 0);
    let foreign_publications = other_events.borrow().len();
    assert_eq!(
        foreign_publications, 0,
        "a player must not receive another player's analysis"
    );
}

#[wasm_bindgen_test]
async fn a_queued_track_publishes_analysis_until_the_pass_settles() {
    let observed = Observations::new();
    let (player, events, _) = observed_player(&observed);
    let track_id = player.append_js(clicks_url()).expect("append");
    player.analyze_js(track_id).expect("analyze accepted");

    let settled = observed
        .until(|| {
            detach(&events)
                .last()
                .is_some_and(|e| boolean(e, "settled") && boolean(e, "beatFinal"))
        })
        .await;

    assert!(
        settled,
        "no publication carries a final grid; {}",
        progress_report(&events, &observed.diagnostics)
    );

    let received = detach(&events);
    let last = received.last().expect("at least one publication");

    assert_eq!(number(last, "trackId"), track_id);
    assert!(boolean(last, "settled"));
    assert!(number(last, "sampleRate") > 0.0);
    assert!(number(last, "sourceFrames") > 0.0);
    assert_eq!(
        keys(last),
        [
            "beatFinal",
            "beats",
            "bpm",
            "downbeats",
            "revision",
            "sampleRate",
            "settled",
            "sourceFrames",
            "trackId",
            "waveform",
        ],
        "the callback receives the published fields and nothing else"
    );

    let waveform: Float32Array = get(last, "waveform").dyn_into().expect("waveform copy");
    assert!(waveform.length() > 0, "a settled pass has a waveform");
    assert_eq!(
        waveform.length() % 3,
        0,
        "a bucket is three band energies wide"
    );

    let beats: Float64Array = get(last, "beats").dyn_into().expect("beats copy");
    let downbeats: Float64Array = get(last, "downbeats").dyn_into().expect("downbeats copy");
    assert_eq!(
        downbeats.length(),
        0,
        "the DSP backend reports beats, never downbeats"
    );
    for index in 0..beats.length() {
        let at = beats.get_index(index);
        assert!(at >= 0.0, "a beat sits on the source timeline");
    }
    let bpm = number(last, "bpm");
    web_sys::console::log_1(&JsValue::from_str(&format!(
        "measured bpm {bpm} over {} beats",
        beats.length()
    )));
    let _ = boolean(last, "beatFinal");

    let revisions = revisions(&events);
    for pair in revisions.windows(2) {
        assert!(
            pair[1] > pair[0],
            "every publication outranks the one before it: {revisions:?}"
        );
    }
}

fn clicks_item() -> Arc<AudioPlayerItem> {
    AudioPlayerItem::new(FfiItemConfig {
        url: clicks_url(),
        abr_mode: None,
        beat_grid: None,
        audio_id: None,
        headers: None,
        uuid_i64: None,
        is_live_stream: false,
        preferred_peak_bitrate: 0.0,
        preferred_peak_bitrate_expensive: 0.0,
    })
}

fn assert_decoded_clicks(events: &Events, track_id: f64) {
    let received = detach(events);
    assert!(
        received
            .iter()
            .all(|event| number(event, "trackId") == track_id)
    );
    let settled = received.last().expect("settled replacement analysis");
    assert!(number(settled, "sampleRate") > 0.0);
    assert!(number(settled, "sourceFrames") > 0.0);
    let waveform: Float32Array = get(settled, "waveform").dyn_into().expect("waveform");
    let energies = waveform.to_vec();
    assert!(!energies.is_empty());
    assert_eq!(energies.len() % 3, 0);
    assert!(energies.iter().all(|energy| energy.is_finite()));
    assert!(
        energies.iter().any(|energy| *energy > 0.0),
        "actual decoded waveform"
    );
    let beats: Float64Array = get(settled, "beats").dyn_into().expect("beats");
    assert!(
        beats.length() > 0,
        "the click fixture yields an actual beat grid"
    );
}

#[wasm_bindgen_test]
async fn partial_replacement_keeps_the_accepted_target_and_publishes_its_analysis() {
    let startup = OutputStartupProbe::new().expect("observe browser output startup");
    let observed = Observations::new();
    let (player, events, player_events) = observed_player(&observed);
    let player = Arc::new(player);
    let old_raw = player.append_js(clicks_url()).expect("append old item");
    if !observed
        .until(|| has_track_event(&player_events, "TrackAdded", old_raw))
        .await
    {
        let progress = progress_report(&events, &observed.diagnostics);
        let snapshot = startup.snapshot().await;
        panic!(
            "the owner never admitted the old item; {progress}; \
             output startup snapshot taken after the deadline={snapshot:?}"
        );
    }
    drop(startup);
    assert_eq!(player.item_count(), 1);
    let old = player.items().pop().expect("published old item");
    let old_id = old.queue_id();
    let old_ref = Arc::downgrade(&old);
    let replacement = clicks_item();
    let replacement_id = replacement.queue_id();
    let replacement_raw =
        f64::from(u32::try_from(replacement_id.as_u64()).expect("fixture routing id fits u32"));
    let replacement_ref = Arc::downgrade(&replacement);

    player
        .replace_item(0, replacement)
        .expect("post replacement insertion");
    player
        .analyze_js(replacement_raw)
        .expect("analysis waits for the pending composite replacement");
    // This removal runs before Replace can post its second Remove.
    player.remove(&old).expect("post old-item removal");
    assert_eq!(player.items()[0].queue_id(), old_id);
    assert_eq!(
        player.item_count(),
        1,
        "posting preserves the owner snapshot"
    );
    assert!(
        replacement_ref.upgrade().is_some(),
        "pending replacement custody"
    );
    drop(old);

    let expected = QueueError::UnknownTrackId(old_id).to_string();
    assert!(
        observed
            .until(|| {
                let refused_second_remove = detach(&player_events).iter().any(|event| {
                    get(event, "kind").as_string().as_deref() == Some("Error")
                        && get(event, "error").as_string().as_deref() == Some(expected.as_str())
                });
                has_track_event(&player_events, "TrackAdded", replacement_raw)
                    && has_track_event(&player_events, "TrackRemoved", old_raw)
                    && refused_second_remove
                    && detach(&events).last().is_some_and(|event| {
                        number(event, "trackId") == replacement_raw
                            && boolean(event, "settled")
                            && boolean(event, "beatFinal")
                    })
            })
            .await,
        "partial replacement did not retain and analyze its accepted target; {}; player events={:?}",
        progress_report(&events, &observed.diagnostics),
        &detach(&player_events)
    );
    assert_eq!(player.item_count(), 1);
    assert_eq!(player.items()[0].queue_id(), replacement_id);
    assert!(old_ref.upgrade().is_none(), "old item custody released");
    assert!(
        replacement_ref.upgrade().is_some(),
        "confirmed replacement custody"
    );
    let errors: Vec<_> = detach(&player_events)
        .iter()
        .filter(|event| get(event, "kind").as_string().as_deref() == Some("Error"))
        .map(|event| get(event, "error").as_string().expect("owner error text"))
        .collect();
    assert_eq!(
        errors,
        [expected],
        "only the composite's second removal is refused"
    );
    assert_decoded_clicks(&events, replacement_raw);

    player.remove_all_items();
    assert!(
        observed
            .until(|| has_track_event(&player_events, "TrackRemoved", replacement_raw))
            .await,
        "the accepted replacement must publish its removal"
    );
    assert_eq!(player.item_count(), 0);
    assert!(
        replacement_ref.upgrade().is_none(),
        "published removal releases the accepted replacement object"
    );
}

#[wasm_bindgen_test]
async fn analyzing_again_starts_a_new_revision_sequence_and_silences_the_old_pass() {
    let startup = OutputStartupProbe::new().expect("observe browser output startup");
    let observed = Observations::new();
    let (player, events, _) = observed_player(&observed);
    let track_id = player.append_js(clicks_url()).expect("append");
    player.analyze_js(track_id).expect("analyze accepted");

    let settled = observed
        .until(|| {
            detach(&events)
                .last()
                .is_some_and(|e| boolean(e, "settled"))
        })
        .await;
    if !settled {
        let progress = progress_report(&events, &observed.diagnostics);
        let snapshot = startup.snapshot().await;
        panic!(
            "the first pass never settled within {DEADLINE:?}; {progress}; \
             output startup snapshot taken after the deadline={snapshot:?}"
        );
    }
    drop(startup);

    let (before, first_source_frames) = {
        let received = detach(&events);
        let settled = received.last().expect("settled first pass");
        (received.len(), number(settled, "sourceFrames"))
    };
    player
        .analyze_js(track_id)
        .expect("second analyze accepted");
    let restarted = observed
        .until(|| {
            let received = detach(&events);
            received.len() > before && received.last().is_some_and(|e| boolean(e, "settled"))
        })
        .await;
    assert!(
        restarted,
        "the restarted pass never settled after publishing {} time(s); {}",
        detach(&events).len() - before,
        progress_report(&events, &observed.diagnostics)
    );
    assert_decoded_clicks(&events, track_id);
    let restarted_source_frames = number(
        detach(&events).last().expect("settled restarted pass"),
        "sourceFrames",
    );
    assert_eq!(restarted_source_frames, first_source_frames);

    let revisions = revisions(&events);
    let suffix = &revisions[before..];
    for pair in suffix.windows(2) {
        assert!(
            pair[1] > pair[0],
            "the restarted pass only moves forward: {suffix:?}"
        );
    }
}

fn keys(value: &JsValue) -> Vec<String> {
    let mut keys = Reflect::own_keys(value)
        .expect("analysis keys")
        .iter()
        .map(|key| key.as_string().expect("string key"))
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys
}
