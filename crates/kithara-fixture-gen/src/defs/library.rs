#![cfg(feature = "library")]

use kithara_platform::time::Duration;
use kithara_test_macros as kithara;
use reqwest::{
    blocking::Client,
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::{
    context::BuildContext,
    flac::{resample_to_flac, unwrap_mp4_to_flac},
    remote_file::{RemoteFileError, fetch_verified},
};

mod consts {
    use super::Duration;

    pub(super) const AUTH_ENV: &str = "KITHARA_DRM_PROD_AUTH_TOKEN";
    pub(super) const FLAC_48K_FORMAT: &[u8] = b"zvuk-flac-48k-v1";
    pub(super) const GRAPHQL_ENDPOINT: &str = "https://zvuk.com/api/v1/graphql/";
    pub(super) const GRAPHQL_TIMEOUT: Duration = Duration::from_secs(30);
    pub(super) const MEDIA_QUERY: &str = "query($ids:[ID!]!){mediaContents(ids:$ids,quality:\"auto\",encodeType:\"fp\"){... on Track{id stream{flac}}}}";
    pub(super) const MP3_EDGE_BASE: &str = "https://cdn-edge.zvq.me/track/streamhq";
    pub(super) const SP_ZV_ENV: &str = "KITHARA_DRM_PROD_SP_ZV_TOKEN";
    pub(super) const STALL: Duration = Duration::from_secs(20);
    pub(super) const TARGET_RATE_48K: u32 = 48_000;
    pub(super) const TIMEOUT: Duration = Duration::from_secs(600);
}

#[derive(Debug, Error)]
enum LibraryError {
    #[error("repository variable {0} is missing")]
    Missing(&'static str),
    #[error("repository variable {0} is not a valid HTTP header value")]
    Header(&'static str),
    #[error("build GraphQL HTTP client: {0}")]
    Client(#[source] reqwest::Error),
    #[error("GraphQL request failed: {0}")]
    GraphQl(String),
    #[error("invalid GraphQL response: {0}")]
    Response(String),
    #[error("invalid library fixture URL: {0}")]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    RemoteFile(#[from] RemoteFileError),
    #[error("unwrap MP4 FLAC container for `{track_id}`: {reason}")]
    Unwrap {
        track_id: &'static str,
        reason: String,
    },
    #[error("unwrapped FLAC `{track_id}` has {actual} bytes, expected {expected}")]
    FlacLength {
        track_id: &'static str,
        actual: u64,
        expected: u64,
    },
    #[error("unwrapped FLAC `{track_id}` sha256 mismatch: {actual} != {expected}")]
    FlacDigest {
        track_id: &'static str,
        actual: String,
        expected: String,
    },
    #[error("resample library FLAC to 48 kHz: {0}")]
    Resample(String),
}

fn graphql_client() -> Result<Client, LibraryError> {
    Client::builder()
        .timeout(consts::GRAPHQL_TIMEOUT)
        .build()
        .map_err(LibraryError::Client)
}

fn resolve_flac_url(client: &Client, track_id: &str) -> Result<Url, LibraryError> {
    resolve_flac_url_with(client, consts::GRAPHQL_ENDPOINT, track_id, |name| {
        std::env::var(name).ok()
    })
}

fn resolve_flac_url_with(
    client: &Client,
    endpoint: &str,
    track_id: &str,
    mut env_var: impl FnMut(&str) -> Option<String>,
) -> Result<Url, LibraryError> {
    let token = env_var(consts::AUTH_ENV)
        .filter(|value| !value.is_empty())
        .ok_or(LibraryError::Missing(consts::AUTH_ENV))?;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static("x-auth-token"),
        HeaderValue::from_str(&token).map_err(|_| LibraryError::Header(consts::AUTH_ENV))?,
    );
    if let Some(sp_zv) = env_var(consts::SP_ZV_ENV).filter(|value| !value.is_empty()) {
        headers.insert(
            HeaderName::from_static("x-sp-zv"),
            HeaderValue::from_str(&sp_zv).map_err(|_| LibraryError::Header(consts::SP_ZV_ENV))?,
        );
    }

    let payload = json!({
        "query": consts::MEDIA_QUERY,
        "variables": { "ids": [track_id] },
    })
    .to_string();
    let response = client
        .post(endpoint)
        .headers(headers)
        .body(payload)
        .send()
        .map_err(|error| LibraryError::GraphQl(error.to_string()))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| LibraryError::GraphQl(error.to_string()))?;
    if !status.is_success() {
        return Err(LibraryError::GraphQl(format!("HTTP {status}")));
    }

    let parsed: Value =
        serde_json::from_str(&body).map_err(|error| LibraryError::Response(error.to_string()))?;
    let raw_url = parsed["data"]["mediaContents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["id"].as_str() == Some(track_id))
        .and_then(|entry| entry["stream"]["flac"].as_str())
        .ok_or_else(|| LibraryError::Response(format!("missing stream.flac for {track_id}")))?;
    Url::parse(raw_url).map_err(LibraryError::Url)
}

fn fetch_and_unwrap_flac(
    url: &Url,
    track_id: &'static str,
    mp4_sha256: &str,
    mp4_len: u64,
    flac_sha256: &str,
    flac_len: u64,
) -> Result<Vec<u8>, LibraryError> {
    let mp4 = fetch_verified(url, mp4_sha256, mp4_len, consts::TIMEOUT, consts::STALL)?;
    let flac =
        unwrap_mp4_to_flac(&mp4).map_err(|reason| LibraryError::Unwrap { track_id, reason })?;
    let actual_len = u64::try_from(flac.len()).unwrap_or(u64::MAX);
    if actual_len != flac_len {
        return Err(LibraryError::FlacLength {
            track_id,
            actual: actual_len,
            expected: flac_len,
        });
    }
    let actual_sha256 = hex::encode(Sha256::digest(&flac));
    if actual_sha256 != flac_sha256 {
        return Err(LibraryError::FlacDigest {
            track_id,
            actual: actual_sha256,
            expected: flac_sha256.to_owned(),
        });
    }
    Ok(flac)
}

fn mp3_edge_url(track_id: &str) -> Result<Url, LibraryError> {
    let mut url = Url::parse(consts::MP3_EDGE_BASE)?;
    url.query_pairs_mut().append_pair("id", track_id);
    Ok(url)
}

fn flac_48k_format() -> Vec<u8> {
    consts::FLAC_48K_FORMAT.to_vec()
}

/// Lossless Zvuk catalogue tracks resolved on cache miss through `GraphQL`
/// (`stream.flac` MP4-wrapped FLAC), unwrapped without re-encoding, and
/// pinned by length and SHA-256 on both containers.
#[kithara::asset(
    ext = "flac",
    content_type = "audio/flac",
    env = ["KITHARA_DRM_PROD_AUTH_TOKEN", "KITHARA_DRM_PROD_SP_ZV_TOKEN"],
    optional
)]
#[case::zvuk_176114086(
    "176114086",
    "437df1a9a3e7299cf03bfa1269d9fe1c83a9f70424f8e29cd5ffe36e5778f31d",
    34_012_307,
    "16c9e4188784d88ed44fd71bb4cbbb7a65a605c3e50cde41659aa109f7d81107",
    33_997_541
)]
#[case::zvuk_158047584(
    "158047584",
    "efc15ac9e24f79d77fc535cc673e70474790d6141a67f18cff9136e26a02adc1",
    36_491_351,
    "c600826dedd0fd2f5e7d752d3a0a4bc2057d629acd6d8fd5fd004b6ef6f1e114",
    36_475_293
)]
#[case::zvuk_48087747(
    "48087747",
    "936135f3a9f9533808b80b9fc3943e872d317bc3c36de043f2f34ef7c792abfa",
    34_837_106,
    "b2ab616446e8667e6a090f0f7ebcf1fce73eb6d339e0599c8339326d2a900cee",
    34_823_680
)]
#[case::zvuk_113675858(
    "113675858",
    "7a56c9345ec2ee424bc488462a631c4fa65b3cb3220bedfbda8ee024adc95bff",
    28_578_814,
    "3ab67511a06d6c6c4e372d32b1231151f3b7fab2bbf711f6fcf451e8150897a9",
    28_568_080
)]
#[case::zvuk_122881119(
    "122881119",
    "265845529b90d03e92f8ad89357f448608903cb7723c58af6717c354bfec7de1",
    23_355_360,
    "dfb1a52017ad358a599c4878709b583b855f388b15e8ec431959eb09500082b3",
    23_346_402
)]
fn library_flac(
    _context: &BuildContext<'_>,
    track_id: &'static str,
    mp4_sha256: &str,
    mp4_len: u64,
    flac_sha256: &str,
    flac_len: u64,
) -> Result<Vec<u8>, LibraryError> {
    let client = graphql_client()?;
    let url = resolve_flac_url(&client, track_id)?;
    fetch_and_unwrap_flac(&url, track_id, mp4_sha256, mp4_len, flac_sha256, flac_len)
}

/// 48 kHz derivatives of the Zvuk 44.1 kHz lossless fixtures for sync and
/// warp tests that pin session-rate sample counts and beat timestamps.
#[kithara::asset(
    ext = "flac",
    content_type = "audio/flac",
    format = flac_48k_format,
    depends_on = ["library_flac_{case}"],
    optional
)]
#[case::zvuk_176114086()]
#[case::zvuk_158047584()]
#[case::zvuk_48087747()]
#[case::zvuk_113675858()]
#[case::zvuk_122881119()]
fn library_flac_48k(
    _context: &BuildContext<'_>,
    inputs: &[&[u8]],
) -> Result<Vec<u8>, LibraryError> {
    let [raw_flac] = inputs else {
        return Err(LibraryError::Resample(
            "expected one unwrapped source FLAC".to_owned(),
        ));
    };
    resample_to_flac(raw_flac, "flac", consts::TARGET_RATE_48K).map_err(LibraryError::Resample)
}

/// Playlist tracks the application is exercised with, published as delivered
/// by the Zvuk CDN edge (`streamhq`): 320 kbit/s MP3, no re-encoding.
#[kithara::asset(ext = "mp3", content_type = "audio/mpeg", optional)]
#[case::zvuk_160997949(
    "160997949",
    "e6d13a5830ae1f0320c2231ed4cc76c543d45f872febda321225f3f38e02a121",
    9_020_603
)]
#[case::zvuk_27390231(
    "27390231",
    "91e3657174821e9a570744d3f3c6b2b7fe09c161d285d08751480554884bb5a4",
    27_984_819
)]
#[case::zvuk_151585912(
    "151585912",
    "9c5aee51a544fb268ef1f5aa42ef28bfc6019ddb7d174b9748f92fc21b6dffdb",
    17_318_137
)]
#[case::zvuk_125475417(
    "125475417",
    "05e52e3ee8ff9e324b7319cfb9bb4f6844588187ef3db63baedd016e7fa6d729",
    20_401_920
)]
#[case::zvuk_138535169(
    "138535169",
    "0c954428a6266a20cb0693ea269d058eaf9e4a4d92b60bd92b968f907e8a331b",
    8_232_750
)]
#[case::zvuk_130432502(
    "130432502",
    "1ee4fb70e14a90b4a0fb0f337f0d8b2682642928a230e1f5f1fd91d79257e278",
    16_042_317
)]
#[case::zvuk_132017169(
    "132017169",
    "156fc1ae2cab368cbaa0c2b8c5eec4adaf3fcc88be4a59e1144f3164a8c0afa7",
    13_842_807
)]
fn library_mp3(
    _context: &BuildContext<'_>,
    track_id: &str,
    sha256: &str,
    length: u64,
) -> Result<Vec<u8>, LibraryError> {
    let url = mp3_edge_url(track_id)?;
    Ok(fetch_verified(
        &url,
        sha256,
        length,
        consts::TIMEOUT,
        consts::STALL,
    )?)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        sync::Arc,
        thread::{self, JoinHandle},
    };

    use kithara_decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory};
    use kithara_encode::{BytesEncodeRequest, BytesEncodeTarget, EncoderFactory};
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::PendingReason;
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use tiny_http::{Response, Server, StatusCode};

    use super::{
        LibraryError, consts, fetch_and_unwrap_flac, graphql_client, mp3_edge_url,
        resolve_flac_url_with,
    };
    use crate::{
        flac::{resample_to_flac, try_backfill_flac_frame_count},
        signal::{Pcm, Wave},
    };

    fn make_box(tag: [u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + body.len()).expect("box size fits u32");
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&tag);
        out.extend_from_slice(body);
        out
    }

    fn make_full_box(tag: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut full = Vec::with_capacity(4 + body.len());
        full.extend_from_slice(&[0; 4]);
        full.extend_from_slice(body);
        make_box(tag, &full)
    }

    fn wrap_flac_in_mp4(raw_flac: &[u8]) -> Vec<u8> {
        assert_eq!(&raw_flac[..4], b"fLaC");
        let mut pos = 4usize;
        loop {
            let hdr = raw_flac[pos];
            let len =
                u32::from_be_bytes([0, raw_flac[pos + 1], raw_flac[pos + 2], raw_flac[pos + 3]])
                    as usize;
            pos += 4 + len;
            if hdr & 0x80 != 0 {
                break;
            }
        }
        let dfla_payload = &raw_flac[4..pos];
        let frames = &raw_flac[pos..];
        let split = frames.len() / 2;
        let sample_sizes = [
            u32::try_from(split).expect("first slice fits u32"),
            u32::try_from(frames.len() - split).expect("second slice fits u32"),
        ];

        let dfla = make_full_box(*b"dfLa", dfla_payload);
        let mut flac_entry_body = vec![0u8; 28];
        flac_entry_body.extend_from_slice(&dfla);
        let flac_entry = make_box(*b"fLaC", &flac_entry_body);
        let mut stsd_body = Vec::with_capacity(8 + flac_entry.len());
        stsd_body.extend_from_slice(&[0; 4]);
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&flac_entry);
        let stsd = make_box(*b"stsd", &stsd_body);

        let mut stsz_body = Vec::with_capacity(8 + sample_sizes.len() * 4);
        stsz_body.extend_from_slice(&0u32.to_be_bytes());
        stsz_body.extend_from_slice(
            &u32::try_from(sample_sizes.len())
                .expect("sample count")
                .to_be_bytes(),
        );
        for sz in sample_sizes {
            stsz_body.extend_from_slice(&sz.to_be_bytes());
        }
        let stsz = make_full_box(*b"stsz", &stsz_body);

        let mut stsc_body = Vec::with_capacity(16);
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        stsc_body.extend_from_slice(
            &u32::try_from(sample_sizes.len())
                .expect("chunk samples")
                .to_be_bytes(),
        );
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        let stsc = make_full_box(*b"stsc", &stsc_body);

        let placeholder_stco = make_full_box(*b"stco", &[0u8; 8]);
        let stbl_size_without = stsd.len() + stsz.len() + stsc.len() + placeholder_stco.len();
        let moov_total = 8 + 8 + 8 + 8 + 8 + stbl_size_without;
        let mdat_payload_offset = u32::try_from(moov_total + 8).expect("mdat offset fits u32");

        let mut stco_body = Vec::with_capacity(8);
        stco_body.extend_from_slice(&1u32.to_be_bytes());
        stco_body.extend_from_slice(&mdat_payload_offset.to_be_bytes());
        let stco = make_full_box(*b"stco", &stco_body);

        let mut stbl_body = Vec::with_capacity(stbl_size_without);
        stbl_body.extend_from_slice(&stsd);
        stbl_body.extend_from_slice(&stsz);
        stbl_body.extend_from_slice(&stsc);
        stbl_body.extend_from_slice(&stco);
        let moov = make_box(
            *b"moov",
            &make_box(
                *b"trak",
                &make_box(
                    *b"mdia",
                    &make_box(*b"minf", &make_box(*b"stbl", &stbl_body)),
                ),
            ),
        );
        let mdat = make_box(*b"mdat", frames);

        let mut mp4 = Vec::with_capacity(moov.len() + mdat.len());
        mp4.extend_from_slice(&moov);
        mp4.extend_from_slice(&mdat);
        mp4
    }

    fn spawn_graphql_and_mp4_server(
        track_id: String,
        mp4: Arc<Vec<u8>>,
    ) -> (String, JoinHandle<()>) {
        let server = Server::http("127.0.0.1:0").expect("bind mock HTTP server");
        let base_url = format!("http://{}", server.server_addr());
        let stream_url = format!("{base_url}/stream.mp4");
        let handle = thread::spawn(move || {
            for mut req in server.incoming_requests().take(2) {
                if req.url() == "/graphql" {
                    let mut body = String::new();
                    req.as_reader()
                        .read_to_string(&mut body)
                        .expect("read GraphQL body");
                    let parsed: Value = serde_json::from_str(&body).expect("parse GraphQL JSON");
                    assert_eq!(
                        parsed["variables"]["ids"][0].as_str(),
                        Some(track_id.as_str())
                    );
                    let auth = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("x-auth-token"))
                        .map(|h| h.value.as_str());
                    assert_eq!(auth, Some("test-auth"));
                    let resp_json = json!({
                        "data": {
                            "mediaContents": [
                                { "id": track_id, "stream": { "flac": stream_url } }
                            ]
                        }
                    })
                    .to_string();
                    let response =
                        Response::from_string(resp_json).with_status_code(StatusCode(200));
                    req.respond(response).expect("send GraphQL response");
                } else if req.url() == "/stream.mp4" {
                    let response =
                        Response::from_data(mp4.as_ref().clone()).with_status_code(StatusCode(200));
                    req.respond(response).expect("send MP4 response");
                } else {
                    let response =
                        Response::from_string("not found").with_status_code(StatusCode(404));
                    req.respond(response).expect("send 404");
                }
            }
        });
        (base_url, handle)
    }

    fn encode_synthetic_flac(rate: u32, frames: usize) -> Vec<u8> {
        let pcm = Pcm::new(rate, 2, frames, Wave::Sawtooth);
        let mut flac = EncoderFactory::encode_bytes(&BytesEncodeRequest {
            pcm: &pcm,
            target: BytesEncodeTarget::Flac,
            bit_rate: None,
        })
        .expect("encode test FLAC")
        .bytes;
        try_backfill_flac_frame_count(&mut flac, frames).expect("backfill frame count");
        flac
    }

    #[kithara::test(native)]
    fn missing_auth_token_reports_the_missing_variable() {
        let client = graphql_client().expect("build client");
        let error =
            resolve_flac_url_with(&client, "http://127.0.0.1:1/graphql", "176114086", |_| None)
                .expect_err("missing token must fail");
        assert!(matches!(error, LibraryError::Missing(consts::AUTH_ENV)));
        assert!(error.to_string().contains(consts::AUTH_ENV));
    }

    #[kithara::test(native, flash(false))]
    fn graphql_mp4_fetch_unwraps_and_verifies_both_digests() {
        let raw_flac = encode_synthetic_flac(44_100, 44_100);
        let flac_sha = hex::encode(Sha256::digest(&raw_flac));
        let flac_len = u64::try_from(raw_flac.len()).expect("flac len");

        let mp4 = Arc::new(wrap_flac_in_mp4(&raw_flac));
        let mp4_sha = hex::encode(Sha256::digest(mp4.as_ref()));
        let mp4_len = u64::try_from(mp4.len()).expect("mp4 len");

        let (base_url, handle) =
            spawn_graphql_and_mp4_server("176114086".to_owned(), Arc::clone(&mp4));
        let client = graphql_client().expect("build client");
        let resolved = resolve_flac_url_with(
            &client,
            &format!("{base_url}/graphql"),
            "176114086",
            |name| match name {
                consts::AUTH_ENV => Some("test-auth".to_owned()),
                consts::SP_ZV_ENV => Some("test-sp".to_owned()),
                _ => None,
            },
        )
        .expect("resolve mock FLAC url");
        let unwrapped = fetch_and_unwrap_flac(
            &resolved,
            "176114086",
            &mp4_sha,
            mp4_len,
            &flac_sha,
            flac_len,
        )
        .expect("fetch and unwrap valid MP4");
        handle.join().expect("mock server thread");
        assert_eq!(unwrapped, raw_flac);

        let (_bad_base, bad_handle) = spawn_graphql_and_mp4_server("176114086".to_owned(), mp4);
        let bad_resolved = resolve_flac_url_with(
            &client,
            &format!("{_bad_base}/graphql"),
            "176114086",
            |name| match name {
                consts::AUTH_ENV => Some("test-auth".to_owned()),
                _ => None,
            },
        )
        .expect("resolve mock FLAC url");
        let bad = fetch_and_unwrap_flac(
            &bad_resolved,
            "176114086",
            &mp4_sha,
            mp4_len,
            "0000000000000000000000000000000000000000000000000000000000000000",
            flac_len,
        )
        .expect_err("corrupt flac digest must fail");
        bad_handle.join().expect("mock server thread");
        assert!(matches!(bad, LibraryError::FlacDigest { .. }));
    }

    #[kithara::test(native)]
    fn mp3_edge_url_targets_zvuk_cdn() {
        let url = mp3_edge_url("27390231").expect("valid CDN edge URL");
        assert_eq!(
            url.as_str(),
            "https://cdn-edge.zvq.me/track/streamhq?id=27390231"
        );
        assert_eq!(url.host_str(), Some("cdn-edge.zvq.me"));
        assert!(consts::GRAPHQL_ENDPOINT.starts_with("https://zvuk.com/"));
    }

    #[kithara::test(native)]
    fn resample_to_flac_converts_44k1_to_48k_with_exact_duration() {
        let source_flac = encode_synthetic_flac(44_100, 44_100 * 2);
        let resampled = resample_to_flac(&source_flac, "flac", 48_000).expect("resample to 48k");

        let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
            .pools(pools())
            .build();
        let mut decoder =
            DecoderFactory::create_with_probe(Cursor::new(resampled), Some("flac"), config)
                .expect("decode resampled 48k FLAC");
        let spec = decoder.spec();
        assert_eq!(spec.sample_rate.get(), 48_000);
        assert_eq!(spec.channels(), 2);

        let mut frames = 0usize;
        loop {
            match decoder.next_chunk().expect("decode chunk") {
                DecoderChunkOutcome::Chunk(chunk) => {
                    frames += chunk.samples.len() / usize::from(spec.channels());
                }
                DecoderChunkOutcome::Advanced
                | DecoderChunkOutcome::Pending(PendingReason::Retry) => continue,
                DecoderChunkOutcome::Pending(reason) => panic!("unexpected pending: {reason:?}"),
                DecoderChunkOutcome::Eof => break,
            }
        }
        assert!(frames.abs_diff(96_000) <= 4, "got {frames} frames");
    }
}
