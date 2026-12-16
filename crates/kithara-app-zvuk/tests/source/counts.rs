use super::*;

#[kithara::test]
async fn an_unavailable_playlist_track_is_marked_without_blocking_its_neighbours() {
    let mut streams: serde_json::Value = serde_json::from_slice(&stream_reply()).unwrap();
    streams["data"]["mediaContents"][1]["streamV3"] = serde_json::Value::Null;
    streams["errors"] = serde_json::json!([{
        "message": "Content stream unavailable",
        "path": ["mediaContents", 1, "streamV3"]
    }]);
    let net = DelayedNet::new(Unimock::new((
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(playlist_reply())),
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(Bytes::from(streams.to_string()))),
    )));
    let mut source = source(net.clone()).await;
    source.select("playlist:1023");
    until(&mut *source, PageStatus::Ready).await;
    assert_eq!(source.read("count"), Some(ReadValue::Text("5 / 215")));
    assert_eq!(source.read("fault_hidden"), Some(ReadValue::Bool(true)));
    let capabilities = source.capabilities();
    assert!(capabilities.can_search && capabilities.has_account && capabilities.supports_quality);
    assert!(!capabilities.offline_supported);
    assert_eq!(
        capabilities.playlist_ops,
        kithara_app_library::PlaylistOps::None
    );
    assert_eq!(
        capabilities.radio_seeds,
        kithara_app_library::RadioSeeds::default()
    );
    assert_eq!(
        source.stream_access(),
        kithara_app_library::StreamAccess::Url
    );
    let resolved = source
        .resolve_stream("1000", None)
        .expect("available track resolves");
    assert!(matches!(resolved.url.scheme(), "http" | "https"));
    assert!(resolved.headers.is_empty());
    assert_eq!(
        source.resolve_stream("1003", None),
        Err(kithara_app_library::SourceFault::UnsupportedMedia)
    );
    assert!(matches!(
        source.open_stream("1000"),
        Err(kithara_app_library::SourceFault::Unsupported("open_stream"))
    ));
    let rows = source.rows(None);
    for (index, row) in rows.iter().enumerate() {
        let unavailable = index == 1;
        assert_eq!(row.muted(), unavailable);
        assert_eq!(row.drag().is_none(), unavailable);
        assert_eq!(source.analysis_key(index).is_none(), unavailable);
        assert!(row.cells().iter().all(|cell| cell.id() != "availability"));
    }
    source.write("query", &WriteValue::Text("birch".into()));
    assert_eq!(source.row_key(0), Some("1003"));
    assert!(source.rows(None)[0].muted());
    release(source, &net).await;
}

/// A collection page filters its loaded rows by title or artist, ignoring case
/// and surrounding space, without a request, and counts them against the
/// service's total.
#[kithara::test]
async fn a_collection_filter_is_local_and_counts_against_the_service_total() {
    let net = DelayedNet::new(Unimock::new((
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(playlist_reply())),
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(stream_reply())),
    )));
    let mut source = source(net.clone()).await;
    source.select("playlist:1023");
    until(&mut *source, PageStatus::Ready).await;
    assert_eq!(source.read("count"), Some(ReadValue::Text("5 / 215")));
    for (query, track) in [("  birch LANE ", "1003"), ("Eli rook", "1006")] {
        source.write("query", &WriteValue::Text(query.into()));
        assert_eq!(source.rows(None).len(), 1, "{query}");
        assert_eq!(source.row_key(0), Some(track));
        assert_eq!(source.read("count"), Some(ReadValue::Text("1 / 215")));
    }
    source.write("query", &WriteValue::Text(String::new()));
    assert_eq!(source.read("count"), Some(ReadValue::Text("5 / 215")));
    source.tick();
    assert_eq!(source.status(), PageStatus::Ready);
    release(source, &net).await;
    assert_eq!(
        net.events(),
        ["start:node", "end:node", "start:node", "end:node"]
    );
}

#[kithara::test]
async fn resolve_stream_keeps_quality_switching_after_navigating_to_another_page() {
    let net = DelayedNet::new(Unimock::new((
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(playlist_reply())),
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(stream_reply())),
    )));
    let mut source = source(net.clone()).await;
    source.select("playlist:1023");
    until(&mut *source, PageStatus::Ready).await;
    assert_eq!(source.rows(None).len(), 5);

    source.select("search");
    assert!(source.rows(None).is_empty());

    let flac = source
        .resolve_stream("zvuk:track:1000", Some("FLAC"))
        .expect("retained track resolves FLAC after leaving page");
    assert_eq!(
        flac.url.as_str(),
        "https://media.example.invalid/1000/flac.flac"
    );
    assert!(flac.cache_scope.is_some());

    let high = source
        .resolve_stream("zvuk:track:1000", Some("MP3 High"))
        .expect("retained track resolves MP3 High after leaving page");
    assert_eq!(
        high.url.as_str(),
        "https://media.example.invalid/1000/high.mp3"
    );

    let auto = source
        .resolve_stream("zvuk:track:1000", Some("AUTO"))
        .expect("retained track resolves AUTO after leaving page");
    assert_eq!(
        auto.url.as_str(),
        "https://media.example.invalid/1000/master.m3u8"
    );

    assert_eq!(
        source.resolve_stream("zvuk:track:9999", Some("FLAC")),
        Err(kithara_app_library::SourceFault::InvalidInput)
    );
    release(source, &net).await;
}
