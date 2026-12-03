use std::{io::Cursor, num::NonZeroUsize};

use axum::{Router, routing::get};
use clap::Parser;
use kithara::platform::{
    CancelScope,
    time::{Duration, timeout},
    tokio::{
        sync::{mpsc, watch},
        task,
    },
};
use kithara_test_fixtures::assets;
use kithara_test_utils::TestHttpServer;
use serde_json::{Value, json};

use crate::{Args, Batch};

#[kithara::test(tokio, multi_thread, native, flash(false))]
async fn cancelling_the_third_track_keeps_two_and_never_starts_the_last_two() {
    let (entered, mut opening) = mpsc::channel(1);
    let (gate, blocked) = watch::channel(false);
    let router = Router::new().route(
        "/third.wav",
        get(move || {
            let entered = entered.clone();
            let mut blocked = blocked.clone();
            async move {
                entered.send(()).await.expect("observer");
                if !*blocked.borrow() {
                    let _ = blocked.changed().await;
                }
                assets::sine_wav_a440_2s().bytes().to_vec()
            }
        }),
    );
    let server = TestHttpServer::new(router).await;
    let path = assets::sine_wav_a440_2s().path().expect("fixture");
    let input = [
        json!({"id":"first","src":path}),
        json!({"id":"second","src":path}),
        json!({"id":"third","src":server.url("/third.wav")}),
        json!({"id":"fourth","src":path}),
        json!({"id":"fifth","src":path}),
    ]
    .into_iter()
    .map(|record| record.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    let args = Args::try_parse_from(["analyze", "--jobs", "1", "--artifacts", "waveform", "-"])
        .expect("args");
    let batch = Batch::try_new(args, Cursor::new(input)).expect("input");
    let scope = CancelScope::new(None);
    let run = task::spawn(batch.run(scope.token(), Vec::new()));
    let opened = timeout(Duration::from_secs(5), opening.recv()).await;
    scope.cancel();
    gate.send(true).expect("release source");
    let (success, output) = run.await.expect("join").expect("batch");
    assert!(opened.expect("third source opens").is_some());
    assert!(!success);
    let records: Vec<Value> = String::from_utf8(output)
        .expect("utf8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("record"))
        .collect();
    assert_eq!(records.len(), 3, "queued tracks must have no records");
    assert_eq!(records[0]["id"], "first");
    assert_eq!(records[1]["id"], "second");
    assert_eq!(records[0]["status"], "complete");
    assert_eq!(records[1]["status"], "complete");
    assert_eq!(
        records[2],
        json!({"id":"third","src":server.url("/third.wav"),"status":"cancelled"})
    );
}

#[kithara::test(tokio, multi_thread, native, flash(false))]
async fn single_job_enqueues_each_result_before_starting_the_next_track() {
    let (entered, mut third_opening) = mpsc::channel(1);
    let (gate, blocked) = watch::channel(false);
    let router = Router::new().route(
        "/third.wav",
        get(move || {
            let entered = entered.clone();
            let mut blocked = blocked.clone();
            async move {
                entered.send(()).await.expect("observer");
                if !*blocked.borrow() {
                    let _ = blocked.changed().await;
                }
                assets::sine_wav_a440_2s().bytes().to_vec()
            }
        }),
    );
    let server = TestHttpServer::new(router).await;
    let path = assets::sine_wav_a440_2s().path().expect("fixture");
    let input = [
        json!({"id":"first","src":path}),
        json!({"id":"second","src":path}),
        json!({"id":"third","src":server.url("/third.wav")}),
    ]
    .into_iter()
    .map(|record| record.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    let args = Args::try_parse_from(["analyze", "--jobs", "1", "--artifacts", "waveform", "-"])
        .expect("args");
    let batch = Batch::try_new(args, Cursor::new(input)).expect("input");
    let scope = CancelScope::new(None);
    let (tx, mut rx) = mpsc::channel(1);
    let run = task::spawn(batch.analyze(NonZeroUsize::MIN, scope.token(), tx));

    assert!(
        timeout(Duration::from_millis(200), third_opening.recv())
            .await
            .is_err(),
        "next track must not start before the previous track enqueues its result"
    );

    let (first, first_outcome) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("first enqueued")
        .expect("first result");
    assert_eq!(first.id, "first");
    assert!(
        first_outcome.is_ok(),
        "first must succeed: {first_outcome:?}"
    );

    let opened = timeout(Duration::from_secs(5), third_opening.recv()).await;
    assert!(opened.expect("third opens once second enqueues").is_some());
    let (second, second_outcome) = rx
        .try_recv()
        .expect("second track result must already be enqueued when third starts");
    assert_eq!(second.id, "second");
    assert!(
        second_outcome.is_ok(),
        "second must succeed: {second_outcome:?}"
    );

    scope.cancel();
    gate.send(true).expect("release third source");
    let (third, _) = timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("third finishes")
        .expect("third result");
    assert_eq!(third.id, "third");
    run.await.expect("join").expect("analyze");
}
