#![cfg(not(target_arch = "wasm32"))]

use aes::{
    Aes128,
    cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use bytes::Bytes;
use kithara::{
    drm::UniqueBinaryCipher,
    net::{ContentRange, Headers, HttpClient, NetOptions, RangeSpec},
    platform::{CancelToken, tokio::task},
};
use kithara_app::{
    pools::{PoolsSection, build as app_pools},
    secret,
};
use kithara_integration_tests::kithara;
use reqwest::Client;
use url::Url;

use super::prod_network::PROD_DRM_TRACK;

fn build_client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("reqwest client")
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
        .collect()
}

fn xor_block(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b).map(|(x, y)| x ^ y).collect()
}

fn analyze_first_block(cipher: &[u8], key: &[u8], iv: &[u8]) -> bool {
    let key_arr = Array::try_from(&key[..16]).unwrap();
    let aes = Aes128::new(&key_arr);
    let mut decoded = [0u8; 16];
    decoded.copy_from_slice(&cipher[..16]);
    aes.decrypt_block((&mut decoded).into());
    let xored = xor_block(&decoded, &iv[..16]);
    matches!(
        &xored[4..8],
        b"styp" | b"moof" | b"sidx" | b"mdat" | b"ftyp"
    )
}

async fn fetch(client: &Client, url: &str, headers: &Headers) -> Result<Vec<u8>, String> {
    let mut req = client.get(url);
    for (k, v) in headers.iter() {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| format!("send: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    Ok(resp
        .bytes()
        .await
        .map_err(|e| format!("body: {e}"))?
        .to_vec())
}

#[kithara::test(tokio, flash(false), timeout(Network))]
async fn prod_chain_sanity_check() {
    let headers = prod_drm_headers();
    let mut key_headers = headers.clone();
    key_headers.insert("X-Encrypted-Key", "aaaaaaaaaaaaaaaa");
    let prod_cipher_key = secret("KITHARA_DRM_PROD_KEY").expect("set KITHARA_DRM_PROD_KEY");
    let client = build_client();

    let blob = fetch(
        &client,
        "https://zvuk.com/keyserver/api/v1/key?track_id=180082552&quality=lq&content_type=track",
        &key_headers,
    )
    .await
    .expect("prod key");
    let segment = fetch(
        &client,
        "https://cdn-hls-slicer.zvuk.com/drm/track/180082552_1/segment-1-slq-a1.m4s",
        &headers,
    )
    .await
    .expect("prod segment");

    let prod_iv = hex_to_bytes("2EC8D6586179CF981FC553B4116442C1");
    let secret = format!("{prod_cipher_key}aaaaaaaaaaaaaaaa");
    let key = UniqueBinaryCipher::new(&secret).decrypt(&Bytes::copy_from_slice(&blob));
    let ok = analyze_first_block(&segment, &key, &prod_iv);
    assert!(ok, "prod decrypt chain regressed");
}

fn prod_drm_headers() -> Headers {
    const USER_AGENT: &str = "OpenPlay - com.zvooq.openplay/4.30.0 (iPhone; iOS 17.5; Scale/3.00)";
    let auth = secret("KITHARA_DRM_PROD_AUTH_TOKEN").expect("set KITHARA_DRM_PROD_AUTH_TOKEN");
    let sp_zv = secret("KITHARA_DRM_PROD_SP_ZV_TOKEN").expect("set KITHARA_DRM_PROD_SP_ZV_TOKEN");
    let mut headers = Headers::default();
    headers.insert("User-Agent", USER_AGENT);
    headers.insert("X-Auth-Token", auth);
    headers.insert("X-SP-ZV", sp_zv);
    headers
}

fn prod_http_client() -> HttpClient {
    HttpClient::new(
        NetOptions::default(),
        app_pools(&PoolsSection::default()).expect("build app pool region"),
        CancelToken::never(),
    )
}

fn pick_first_variant(master: &str) -> String {
    master
        .lines()
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .expect("master playlist must list at least one variant URI")
        .trim()
        .to_owned()
}

fn parse_media(media: &str) -> (Option<String>, Vec<String>) {
    let mut init: Option<String> = None;
    let mut segments = Vec::new();
    for line in media.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            for attr in rest.split(',') {
                if let Some(v) = attr.trim().strip_prefix("URI=") {
                    init = Some(v.trim_matches('"').to_owned());
                }
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            segments.push(line.to_owned());
        }
    }
    (init, segments)
}

#[kithara::test(tokio, flash(false), timeout(Network))]
async fn prod_drm_range_get_probe_returns_full_size_map() {
    const PROBE_BURST_SEGMENTS: usize = 32;
    const PROBE_BURST_CONCURRENCY: usize = 8;

    let client = prod_http_client();
    let headers = prod_drm_headers();
    let master_url = Url::parse(PROD_DRM_TRACK).expect("master URL");

    let master_bytes = client
        .get_bytes(master_url.clone(), Some(headers.clone()))
        .await
        .expect("fetch master playlist");
    let master = String::from_utf8(master_bytes.to_vec()).expect("master is UTF-8");

    let media_rel = pick_first_variant(&master);
    let media_url = master_url.join(&media_rel).expect("resolve media URL");
    assert_eq!(media_url.origin(), master_url.origin());
    let media_bytes = client
        .get_bytes(media_url.clone(), Some(headers.clone()))
        .await
        .expect("fetch media playlist");
    let media = String::from_utf8(media_bytes.to_vec()).expect("media is UTF-8");
    let (init_rel, segments_rel) = parse_media(&media);
    let init_rel = init_rel.expect("DRM media playlist carries #EXT-X-MAP");

    assert!(segments_rel.len() >= PROBE_BURST_SEGMENTS);
    let mut urls: Vec<Url> = Vec::with_capacity(1 + PROBE_BURST_SEGMENTS);
    urls.push(media_url.join(&init_rel).expect("resolve init URL"));
    for seg in segments_rel.iter().take(PROBE_BURST_SEGMENTS) {
        urls.push(media_url.join(seg).expect("resolve segment URL"));
    }

    assert!(urls.iter().all(|url| url.origin() == master_url.origin()));
    for chunk in urls.chunks(PROBE_BURST_CONCURRENCY) {
        let mut handles = Vec::with_capacity(chunk.len());
        for url in chunk {
            let client = client.clone();
            let headers = headers.clone();
            let url = url.clone();
            handles.push(task::spawn(async move {
                let stream = client
                    .get_range(url, RangeSpec::new(0, Some(0)), Some(headers))
                    .await
                    .expect("range probe");
                let range = stream
                    .headers
                    .get("content-range")
                    .expect("missing Content-Range")
                    .parse::<ContentRange>()
                    .expect("invalid Content-Range");
                assert_eq!((range.start(), range.end()), (0, 0));
                assert!(range.total().is_some_and(|size| size > 0));
            }));
        }
        for handle in handles {
            handle.await.expect("range probe task");
        }
    }
}
