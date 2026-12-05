use kithara::platform::time::Duration;
use kithara_integration_tests::{HlsFixtureBuilder, TestServerHelper, kithara};
use kithara_test_fixtures::SignalAsset;
use reqwest::Client;

#[kithara::test(tokio, timeout(Duration::from_secs(5)), hang_timeout_secs(1))]
async fn test_test_server_helper_serves_audio_fixture_urls(
    #[future(awt)] server: TestServerHelper,
) {
    let wav_url = server.signal(SignalAsset::WAV_SAW_1S);
    let mp3_url = server.signal(SignalAsset::MP3_TRACK_SINE440_187S);

    assert!(wav_url.as_str().starts_with("http://127.0.0.1:"));
    assert!(mp3_url.as_str().starts_with("http://127.0.0.1:"));
    assert!(wav_url.path().starts_with("/signal/"));
    assert!(wav_url.path().ends_with(".wav"));
    assert!(mp3_url.path().starts_with("/signal/"));
    assert!(mp3_url.path().ends_with(".mp3"));
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(5)), hang_timeout_secs(1))]
#[case("wav", "audio/wav", "WAV file")]
#[case("mp3", "audio/mpeg", "MP3 file")]
async fn test_test_server_helper_serves_format(
    #[case] format: &str,
    #[case] content_type: &str,
    #[case] desc: &str,
    #[future(awt)] server: TestServerHelper,
) {
    let client = Client::new();

    let url = match format {
        "wav" => server.signal(SignalAsset::WAV_SAW_1S),
        "mp3" => server.signal(SignalAsset::MP3_TRACK_SINE440_187S),
        _ => panic!("Unknown format: {}", format),
    };

    let response = client
        .get(url)
        .send()
        .await
        .unwrap_or_else(|e| panic!("Failed to fetch {}: {}", desc, e));

    assert_eq!(response.status(), 200, "{}: status", desc);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        content_type,
        "{}: content-type",
        desc
    );

    let content_length: usize = response
        .headers()
        .get("content-length")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();

    assert!(content_length > 0, "{}: content length should be > 0", desc);
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(5)), hang_timeout_secs(1))]
async fn test_create_packaged_hls_returns_stable_typed_urls(
    #[future(awt)] server: TestServerHelper,
) {
    let created = server
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(4)
                .segment_duration_secs(1.0)
                .packaged_audio_aac_lc(44_100, 2),
        )
        .await
        .expect("create HLS fixture");

    let master_url = created.master_url();
    let media_url = created.media_url(0);
    let init_url = created.init_url(0);
    let segment_url = created.segment_url(0, 0);
    let token = created.token().to_string();

    assert!(master_url.path().contains(&token));
    assert!(media_url.path().contains(&token));
    assert!(init_url.path().contains(&token));
    assert!(segment_url.path().contains(&token));

    let client = Client::new();
    let master = client.get(master_url).send().await.unwrap();
    let init = client.get(init_url).send().await.unwrap();
    let segment = client.get(segment_url).send().await.unwrap();

    assert_eq!(master.status(), 200);
    assert_eq!(
        master.headers().get("content-type").unwrap(),
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(init.status(), 200);
    assert_eq!(init.headers().get("content-type").unwrap(), "audio/mp4");
    assert_eq!(segment.status(), 200);
    assert_eq!(segment.headers().get("content-type").unwrap(), "audio/mp4");
    assert!(!init.bytes().await.unwrap().is_empty());
    assert!(!segment.bytes().await.unwrap().is_empty());
}

#[kithara::fixture]
async fn server() -> TestServerHelper {
    TestServerHelper::new().await
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(5)), hang_timeout_secs(1))]
async fn output_meter_fixture_has_left_right_and_silence_passages(
    #[future(awt)] server: TestServerHelper,
) {
    let url = server.url("/signal/output_meter_wav_sequence.wav");
    let wav = Client::new()
        .get(url)
        .send()
        .await
        .expect("serve the meter fixture")
        .error_for_status()
        .expect("fixture exists")
        .bytes()
        .await
        .expect("read the WAV");

    const HEADER_BYTES: usize = 44;
    const PASSAGE_BYTES: usize = 44_100 * 4 * 4;
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(&wav[20..24], &[1, 0, 2, 0]);
    assert_eq!(&wav[24..28], &44_100_u32.to_le_bytes());
    assert_eq!(&wav[34..36], &16_u16.to_le_bytes());
    let pcm = &wav[HEADER_BYTES..];
    assert_eq!(pcm.len(), 3 * PASSAGE_BYTES);
    for (passage, expected) in
        pcm.as_chunks::<PASSAGE_BYTES>()
            .0
            .iter()
            .zip([[16_384, 0], [0, 8_192], [0, 0]])
    {
        let peaks = passage
            .as_chunks::<4>()
            .0
            .iter()
            .fold([0, 0], |[left, right], frame| {
                [
                    left.max(i16::from_le_bytes([frame[0], frame[1]]).unsigned_abs()),
                    right.max(i16::from_le_bytes([frame[2], frame[3]]).unsigned_abs()),
                ]
            });
        assert_eq!(peaks, expected);
    }
}
