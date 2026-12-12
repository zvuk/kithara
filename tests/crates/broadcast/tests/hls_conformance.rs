use kithara::platform::tokio::task::spawn_blocking;
use kithara_integration_tests::packed_audio::{PackedSegment, TIMESTAMP_BITS};
use kithara_test_fixtures::integration_fixtures::origin_tone;

use super::origin::{Origin, Playlist, SAMPLE_RATE, WINDOW};

const MIN_TARGETS: f64 = 3.0;
const AU_SLACK: f64 = 1.0;
const SAMPLES_PER_AU: f64 = 1_024.0;
const TIMESTAMP_SLACK: u64 = 1;

#[kithara::test(tokio)]
async fn the_live_playlist_obeys_the_reload_rules(origin_tone: Vec<f32>) {
    const POLLS: usize = 4;
    const SEGMENTS_PER_POLL: u64 = 2;

    let origin = Origin::start(origin_tone);
    let listed = u64::try_from(WINDOW).expect("the window fits");

    let mut polls = Vec::with_capacity(POLLS);
    for poll in 0..POLLS {
        origin
            .advance_to(listed + SEGMENTS_PER_POLL * u64::try_from(poll).expect("fits"))
            .await;
        polls.push(Playlist::parse(origin.media_playlist().await));
    }

    for playlist in &polls {
        assert_eq!(
            playlist.target_text, polls[0].target_text,
            "the target duration must not change between reloads: {}",
            playlist.text
        );
        assert!(
            playlist.spans() >= MIN_TARGETS * playlist.target,
            "a live playlist spans at least three target durations: {}",
            playlist.text
        );
        for entry in &playlist.entries {
            assert!(
                entry.seconds.round() <= playlist.target,
                "{} rounds past the {} s target duration",
                entry.extinf,
                playlist.target
            );
        }
    }

    for pair in polls.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        assert!(
            after.media_sequence >= before.media_sequence,
            "the media sequence never goes back"
        );
        assert!(
            after.discontinuity_sequence >= before.discontinuity_sequence,
            "the discontinuity sequence never goes back"
        );

        let gone = usize::try_from(after.media_sequence - before.media_sequence).expect("fits");
        assert!(
            gone <= before.entries.len(),
            "the playlist advanced past segments a client never saw"
        );
        let overlap = &before.entries[gone..];
        assert_eq!(
            overlap,
            &after.entries[..overlap.len()],
            "the segments both reloads list must be identical, and new ones append"
        );
    }
    let last = polls.last().expect("the polls were collected");
    assert!(
        last.media_sequence > polls[0].media_sequence,
        "the window slid across the polls"
    );
}

#[kithara::test(tokio)]
async fn an_intake_gap_is_signalled_for_a_client_to_resynchronise(origin_tone: Vec<f32>) {
    let origin = Origin::start(origin_tone);
    let listed = u64::try_from(WINDOW).expect("the window fits");
    origin.advance_to(2).await;
    let before = Playlist::parse(origin.media_playlist().await);

    origin.drop_samples(u64::from(SAMPLE_RATE));
    origin.advance_to(5).await;
    let marked = Playlist::parse(origin.media_playlist().await);

    assert!(
        marked.text.contains("#EXT-X-DISCONTINUITY\n"),
        "the segment after the gap is discontinuous: {}",
        marked.text
    );
    assert_eq!(
        marked.target_text, before.target_text,
        "the segment the gap cut short must not lower the announced target duration: {}",
        marked.text
    );
    assert_eq!(
        marked.discontinuity_sequence, before.discontinuity_sequence,
        "a listed discontinuity is still the client's to see"
    );

    origin.advance_to(listed + 4).await;
    let slid = Playlist::parse(origin.media_playlist().await);

    assert!(
        !slid.text.contains("#EXT-X-DISCONTINUITY\n"),
        "the discontinuity has left the playlist: {}",
        slid.text
    );
    assert_eq!(
        slid.discontinuity_sequence,
        before.discontinuity_sequence + 1,
        "a client reloading here can still place the discontinuity: {}",
        slid.text
    );
}

#[kithara::test(tokio)]
async fn every_segment_is_a_packed_audio_segment(origin_tone: Vec<f32>) {
    let origin = Origin::start(origin_tone);
    origin
        .advance_to(u64::try_from(WINDOW).expect("fits"))
        .await;

    let playlist = Playlist::parse(origin.media_playlist().await);
    let mut segments = Vec::new();
    for entry in &playlist.entries {
        let bytes = origin
            .get(&format!("v/0/{}", entry.uri))
            .await
            .expect("a listed segment is fetchable");
        let parsed = PackedSegment::parse(&bytes)
            .unwrap_or_else(|error| panic!("{} is not packed audio: {error}", entry.uri));
        segments.push((entry.clone(), parsed));
    }

    let first = segments.first().expect("a segment").1.frames[0];
    for (entry, segment) in &segments {
        assert_eq!(
            segment.timestamp >> TIMESTAMP_BITS,
            0,
            "{}: the section 3.4 timestamp uses 33 bits",
            entry.uri
        );
        assert_eq!(
            &segment.timestamp_bytes[..3],
            &[0, 0, 0],
            "{}: the top 31 bits of the timestamp are zero",
            entry.uri
        );

        for frame in &segment.frames {
            assert_eq!(
                (frame.profile, frame.sample_rate, frame.channels),
                (first.profile, first.sample_rate, first.channels),
                "{}: every ADTS frame describes the same audio",
                entry.uri
            );
        }
        assert!(
            (segment.frame_seconds() - entry.seconds).abs()
                <= AU_SLACK * SAMPLES_PER_AU / f64::from(first.sample_rate),
            "{}: {} frames carry {:.3} s against the declared {:.3} s",
            entry.uri,
            segment.frames.len(),
            segment.frame_seconds(),
            entry.seconds
        );
    }

    for pair in segments.windows(2) {
        let expected = pair[0].1.next_timestamp();
        assert!(
            pair[1].1.timestamp.abs_diff(expected) <= TIMESTAMP_SLACK,
            "{} opens at {} where {} ends at {expected}",
            pair[1].0.uri,
            pair[1].1.timestamp,
            pair[0].0.uri
        );
    }
}

#[kithara::test(tokio)]
async fn a_stopped_playlist_is_frozen(origin_tone: Vec<f32>) {
    let origin = Origin::start(origin_tone);
    origin.advance_to(3).await;
    let origin = spawn_blocking(move || {
        origin.handle.stop();
        origin
    })
    .await
    .expect("broadcast drain task completes");

    let first = origin.media_playlist().await;
    let second = origin.media_playlist().await;

    assert!(first.contains("#EXT-X-ENDLIST\n"));
    assert_eq!(first, second, "a finished playlist never changes again");
}

#[kithara::test(tokio)]
async fn the_master_playlist_declares_the_stream(origin_tone: Vec<f32>) {
    let origin = Origin::start(origin_tone);

    let master = origin.get("master.m3u8").await.expect("a master playlist");
    let master = String::from_utf8(master.to_vec()).expect("the master playlist is text");
    let variant = master
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-STREAM-INF:"))
        .expect("the master declares one variant");

    let attributes: Vec<&str> = variant.split(',').collect();
    let bandwidth = attributes
        .iter()
        .find_map(|attribute| attribute.strip_prefix("BANDWIDTH="))
        .expect("the variant declares a bandwidth");
    assert!(
        bandwidth.parse::<u64>().expect("a numeric bandwidth") > 0,
        "BANDWIDTH must be a positive bit rate"
    );
    assert!(
        attributes.contains(&"CODECS=\"mp4a.40.2\""),
        "the variant declares AAC-LC: {variant}"
    );
}
