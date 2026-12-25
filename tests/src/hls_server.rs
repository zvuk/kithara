use kithara::{platform::time::Duration, stream::AudioCodec};
use url::Url;

use crate::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper,
    fixture_protocol::{
        DataMode, DelayRule, EncryptionRequest, GaplessEncoding, InitMode, PackagedAudioRequest,
        PackagedAudioSource, PackagedAudioVariantOverride, PackagedSignal,
    },
    hls_fixture::{aes128_iv, aes128_key_bytes, aes128_plaintext_segment, init_data},
};

/// HE-AAC v2, two AAC-LC qualities and FLAC at production bandwidths.
/// Two of eight segments give enough data for cold Auto startup.
#[must_use]
pub fn startup_codec_ladder() -> HlsFixtureBuilder {
    HlsFixtureBuilder::new()
        .variant_count(4)
        .segments_per_variant(8)
        .segment_duration_secs(3.0)
        .variant_bandwidths(vec![64_000, 129_000, 257_000, 1_660_000])
        .packaged_audio(PackagedAudioRequest {
            codec: AudioCodec::AacLc,
            sample_rate: 44_100,
            channels: 2,
            timescale: Some(44_100),
            bit_rate: Some(128_000),
            source: PackagedAudioSource::Signal(PackagedSignal::Sawtooth),
            variant_overrides: vec![
                PackagedAudioVariantOverride {
                    variant: 0,
                    codec: Some(AudioCodec::AacHeV2),
                    bit_rate: Some(64_000),
                    ..Default::default()
                },
                PackagedAudioVariantOverride {
                    variant: 2,
                    bit_rate: Some(256_000),
                    ..Default::default()
                },
                PackagedAudioVariantOverride {
                    variant: 3,
                    codec: Some(AudioCodec::Flac),
                    ..Default::default()
                },
            ],
            start_frame: None,
            encoder_delay: None,
            trailing_delay: None,
            gapless_encoding: GaplessEncoding::default(),
        })
}

/// Three 200 kB test-pattern variants padded with `0xFF`.
#[must_use]
pub fn test_pattern_ladder() -> HlsFixtureBuilder {
    HlsFixtureBuilder::new().variant_count(3)
}

#[kithara::fixture]
pub async fn test_pattern_hls() -> CreatedHls {
    TestServerHelper::new()
        .await
        .create_hls(test_pattern_ladder())
        .await
        .expect("create the test-pattern ladder")
}

#[must_use]
pub fn aes128_encryption() -> EncryptionRequest {
    EncryptionRequest {
        key_hex: hex::encode(aes128_key_bytes()),
        iv_hex: Some(hex::encode(aes128_iv())),
    }
}

#[must_use]
pub fn aes128_segment() -> HlsFixtureBuilder {
    let plaintext = aes128_plaintext_segment();
    let segment_size = plaintext.len();
    HlsFixtureBuilder::new()
        .segments_per_variant(1)
        .segment_size(segment_size)
        .data_mode(DataMode::CustomDataPerVariant(vec![plaintext]))
        .encryption(aes128_encryption())
        .head_reported_segment_size(segment_size)
}

/// Three binary ABR variants; variant 2 delays segment 0.
#[must_use]
pub fn abr_binary_ladder(init: bool, v2_segment0_delay: Duration) -> HlsFixtureBuilder {
    let init_mode = if init {
        InitMode::Custom((0..3).map(init_data).collect())
    } else {
        InitMode::None
    };
    HlsFixtureBuilder::new()
        .variant_count(3)
        .variant_bandwidths(vec![256_000, 512_000, 1_024_000])
        .data_mode(DataMode::AbrBinary)
        .init_mode(init_mode)
        .head_reported_segment_size(200_000)
        .delay_rules(vec![DelayRule {
            variant: Some(2),
            segment_eq: Some(0),
            segment_gte: None,
            delay_ms: u64::try_from(v2_segment0_delay.as_millis()).expect("delay fits in u64"),
        }])
}

/// Four-variant AAC+FLAC ladder over 37 x 6 s matching production masters.
#[must_use]
pub fn mixed_codec_ladder() -> HlsFixtureBuilder {
    HlsFixtureBuilder::new()
        .variant_count(4)
        .segments_per_variant(37)
        .segment_duration_secs(6.0)
        .variant_bandwidths(vec![66_005, 134_107, 269_930, 988_758])
        .packaged_audio_aac_lc(44_100, 2)
        .override_variant_codec(3, AudioCodec::Flac)
}

/// AES-128 variant of [`mixed_codec_ladder`].
#[must_use]
pub fn mixed_codec_ladder_encrypted() -> HlsFixtureBuilder {
    mixed_codec_ladder().encryption(aes128_encryption())
}

pub async fn mixed_codec_ladder_url(server: &TestServerHelper, encrypted: bool) -> Url {
    let ladder = if encrypted {
        mixed_codec_ladder_encrypted()
    } else {
        mixed_codec_ladder()
    };
    server
        .create_hls(ladder)
        .await
        .expect("create the mixed-codec ladder")
        .master_url()
}

/// Default three-variant AAC-LC fMP4 ladder (4 s segments).
#[must_use]
pub fn packaged_ladder() -> HlsFixtureBuilder {
    HlsFixtureBuilder::new()
        .variant_count(3)
        .segments_per_variant(3)
        .segment_duration_secs(4.0)
        .variant_bandwidths(vec![1_280_000, 2_560_000, 5_120_000])
        .packaged_audio_aac_lc(44_100, 2)
}

#[must_use]
pub fn packaged_ladder_encrypted() -> HlsFixtureBuilder {
    packaged_ladder()
        .variant_count(1)
        .variant_bandwidths(vec![1_280_000])
        .encryption(aes128_encryption())
}

#[kithara::fixture]
pub async fn packaged_hls() -> CreatedHls {
    TestServerHelper::new()
        .await
        .create_hls(packaged_ladder())
        .await
        .expect("create the packaged ladder")
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara::platform::{
        flash::real_io,
        time::{self, Duration},
        tokio,
    };

    use super::packaged_ladder;
    use crate::{TestServerHelper, kithara};

    // Hold `RealIoScope` around raw `reqwest` waits so flash paces the clock
    // to real socket time instead of expiring timeouts early.
    #[kithara::test(tokio)]
    async fn segment_gate_withholds_get_until_release() {
        let helper = TestServerHelper::new().await;
        let hls = helper
            .create_hls(packaged_ladder())
            .await
            .expect("create packaged ladder");
        let gate = helper.register_segment_gate(hls.token(), 0, 1);
        let url = hls.segment_url(0, 1);
        assert_eq!(gate.requested(), 0, "no GET before the test fires one");

        let _real_io = real_io();

        let fetch = tokio::task::spawn(async move { reqwest::get(url).await.map(|r| r.status()) });

        time::timeout(Duration::from_secs(5), async {
            while gate.requested() == 0 {
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("withheld segment GET should reach the server within budget");

        assert!(
            !fetch.is_finished(),
            "withheld segment GET must not complete before release"
        );

        gate.release();

        let status = time::timeout(Duration::from_secs(5), fetch)
            .await
            .expect("released GET should complete within budget")
            .expect("segment GET task joins")
            .expect("segment GET succeeds");
        assert!(
            status.is_success() || status.as_u16() == 206,
            "released segment GET should succeed, got {status}"
        );
        assert_eq!(gate.requested(), 1, "exactly one GET parked on the gate");
    }

    // Hold `RealIoScope` around raw `reqwest` waits so flash paces the clock
    // to real socket time (same pattern as the sibling test).
    #[kithara::test(tokio)]
    async fn segment_size_gate_reports_zero_until_release_head() {
        let helper = TestServerHelper::new().await;
        let hls = helper
            .create_hls(packaged_ladder())
            .await
            .expect("create packaged ladder");
        let gate = helper.register_segment_gate(hls.token(), 0, 1);
        gate.withhold_head();
        gate.release();
        let url = hls.segment_url(0, 1);
        assert_eq!(
            gate.head_requested(),
            0,
            "no HEAD before the test fires one"
        );

        let _real_io = real_io();

        let withheld = time::timeout(
            Duration::from_secs(5),
            reqwest::Client::new().head(url.clone()).send(),
        )
        .await
        .expect("HEAD must not park while size is withheld")
        .expect("withheld-size HEAD succeeds");
        assert!(withheld.status().is_success());
        assert_eq!(
            withheld
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok()),
            Some("0"),
            "withheld size must be reported as Content-Length: 0"
        );
        assert_eq!(gate.head_requested(), 1, "HEAD reached the gate");

        gate.release_head();
        let revealed = time::timeout(
            Duration::from_secs(5),
            reqwest::Client::new().head(url).send(),
        )
        .await
        .expect("HEAD completes")
        .expect("revealed-size HEAD succeeds");
        let revealed_len: u64 = revealed
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .expect("revealed HEAD carries a content-length");
        assert!(
            revealed_len > 0,
            "released size must report the true (non-zero) length, got {revealed_len}"
        );

        let body = time::timeout(Duration::from_secs(5), reqwest::get(hls.segment_url(0, 1)))
            .await
            .expect("body GET completes (never parked by the size gate)")
            .expect("body GET succeeds");
        assert!(body.status().is_success() || body.status().as_u16() == 206);
    }

    #[kithara::test(tokio)]
    async fn segment_gate_allows_range_size_probe_while_body_get_is_withheld() {
        let helper = TestServerHelper::new().await;
        let hls = helper
            .create_hls(packaged_ladder())
            .await
            .expect("create packaged ladder");
        let gate = helper.register_segment_gate(hls.token(), 0, 1);
        let url = hls.segment_url(0, 1);

        let _real_io = real_io();

        let body_fetch = {
            let url = url.clone();
            tokio::task::spawn(async move { reqwest::get(url).await.map(|r| r.status()) })
        };

        time::timeout(Duration::from_secs(5), async {
            while gate.requested() == 0 {
                time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("withheld segment body GET should reach the server within budget");

        let probe = time::timeout(
            Duration::from_secs(1),
            reqwest::Client::new()
                .get(url)
                .header(reqwest::header::RANGE, "bytes=0-0")
                .send(),
        )
        .await
        .expect("Range: bytes=0-0 size probe must not park on the body gate")
        .expect("Range: bytes=0-0 size probe succeeds");
        assert_eq!(probe.status().as_u16(), 206);
        assert_eq!(
            helper.size_probe_count(hls.token(), 0, 1),
            1,
            "Range: bytes=0-0 probe must be recorded"
        );
        assert_eq!(
            gate.requested(),
            1,
            "Range: bytes=0-0 probe must not increment body gate count"
        );
        assert!(
            !body_fetch.is_finished(),
            "full-body GET remains withheld until release"
        );

        gate.release();
        let status = time::timeout(Duration::from_secs(5), body_fetch)
            .await
            .expect("released GET completes")
            .expect("body GET task joins")
            .expect("body GET succeeds");
        assert!(status.is_success() || status.as_u16() == 206);
    }
}
