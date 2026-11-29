use std::{collections::HashMap, fs, path::Path};

use hls_m3u8::{MasterPlaylist, MediaPlaylist, tags::VariantStream};
use kithara_platform::time::Duration;
use reqwest::{
    blocking::Client,
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

mod consts {
    pub(super) const GRAPHQL_ENDPOINT: &str = "https://zvuk.com/api/v1/graphql/";
    pub(super) const AUTH_ENV: &str = "KITHARA_DRM_PROD_AUTH_TOKEN";
    pub(super) const SP_ZV_ENV: &str = "KITHARA_DRM_PROD_SP_ZV_TOKEN";
    pub(super) const HTTP_TIMEOUT_SECS: u64 = 120;
    pub(super) const PLAYLIST_QUERY: &str = "query($ids:[ID!]!){playlists(ids:$ids){id title tracks{id title duration artists{title}}}}";
    pub(super) const MEDIA_QUERY: &str = "query($ids:[ID!]!){mediaContents(ids:$ids,quality:\"auto\",encodeType:\"fp\"){... on Track{id stream{mid high flac} streamV3{hls expire}}}}";
}

#[derive(Debug, Clone)]
pub(crate) struct CandidateMeta {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) declared_duration_secs: Option<u64>,
    pub(crate) mid_url: Option<String>,
    pub(crate) high_url: Option<String>,
    pub(crate) flac_url: Option<String>,
    pub(crate) hls_url: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct VariantTopology {
    pub(crate) uri: String,
    pub(crate) bandwidth: u64,
    pub(crate) codecs: String,
    pub(crate) segments: usize,
    pub(crate) target_duration_secs: u64,
    pub(crate) total_duration_secs: f64,
    pub(crate) tail_duration_secs: f64,
    pub(crate) has_end_list: bool,
    pub(crate) has_map: bool,
    pub(crate) key_count: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct LadderTopology {
    pub(crate) master_url: String,
    pub(crate) variants: Vec<VariantTopology>,
}

pub(crate) fn http_client() -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(consts::HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|error| format!("build HTTP client: {error}"))
}

fn graphql_headers() -> Result<HeaderMap, String> {
    let token = std::env::var(consts::AUTH_ENV)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing required environment variable {}", consts::AUTH_ENV))?;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static("x-auth-token"),
        HeaderValue::from_str(&token).map_err(|_| "invalid x-auth-token header")?,
    );
    if let Ok(sp_zv) = std::env::var(consts::SP_ZV_ENV)
        && !sp_zv.is_empty()
    {
        headers.insert(
            HeaderName::from_static("x-sp-zv"),
            HeaderValue::from_str(&sp_zv).map_err(|_| "invalid x-sp-zv header")?,
        );
    }
    Ok(headers)
}

fn post_graphql(client: &Client, query: &str, variables: &Value) -> Result<Value, String> {
    let headers = graphql_headers()?;
    let payload = json!({ "query": query, "variables": variables }).to_string();
    let response = client
        .post(consts::GRAPHQL_ENDPOINT)
        .headers(headers)
        .body(payload)
        .send()
        .map_err(|error| format!("GraphQL request failed: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|error| format!("read GraphQL body: {error}"))?;
    if !status.is_success() {
        return Err(format!("GraphQL answered HTTP {status}"));
    }
    serde_json::from_str(&body).map_err(|error| format!("parse GraphQL JSON: {error}"))
}

pub(crate) fn fetch_playlist_candidates(
    client: &Client,
    playlist_id: &str,
) -> Result<Vec<CandidateMeta>, String> {
    let pl_json = post_graphql(
        client,
        consts::PLAYLIST_QUERY,
        &json!({ "ids": [playlist_id] }),
    )?;
    let ids = extract_playlist_ids(&pl_json);
    let streams_json = post_graphql(client, consts::MEDIA_QUERY, &json!({ "ids": ids }))?;
    parse_candidates(&streams_json, Some(&pl_json))
}

pub(crate) fn fetch_track_candidates(
    client: &Client,
    ids: &[String],
) -> Result<Vec<CandidateMeta>, String> {
    let streams_json = post_graphql(client, consts::MEDIA_QUERY, &json!({ "ids": ids }))?;
    parse_candidates(&streams_json, None)
}

pub(crate) fn load_candidates_from_files(
    streams_path: &Path,
    playlist_path: Option<&Path>,
) -> Result<Vec<CandidateMeta>, String> {
    let streams_raw = fs::read_to_string(streams_path)
        .map_err(|error| format!("read {}: {error}", streams_path.display()))?;
    let streams_json: Value = serde_json::from_str(&streams_raw)
        .map_err(|error| format!("parse streams JSON: {error}"))?;
    let playlist_json = match playlist_path {
        Some(path) => {
            let raw = fs::read_to_string(path)
                .map_err(|error| format!("read {}: {error}", path.display()))?;
            Some(
                serde_json::from_str(&raw)
                    .map_err(|error| format!("parse playlist JSON: {error}"))?,
            )
        }
        None => None,
    };
    parse_candidates(&streams_json, playlist_json.as_ref())
}

fn extract_playlist_ids(playlist_json: &Value) -> Vec<String> {
    playlist_json["data"]["playlists"][0]["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|track| track["id"].as_str().map(str::to_owned))
        .collect()
}

fn parse_candidates(
    streams_json: &Value,
    playlist_json: Option<&Value>,
) -> Result<Vec<CandidateMeta>, String> {
    let mut meta_by_id: HashMap<String, (String, Option<u64>)> = HashMap::new();
    let mut ordered_ids = Vec::new();
    if let Some(pl) = playlist_json
        && let Some(tracks) = pl["data"]["playlists"][0]["tracks"].as_array()
    {
        for track in tracks {
            if let Some(id) = track["id"].as_str() {
                let artist = track["artists"][0]["title"].as_str().unwrap_or("?");
                let title = track["title"].as_str().unwrap_or("?");
                let duration = track["duration"].as_u64();
                meta_by_id.insert(id.to_owned(), (format!("{artist} - {title}"), duration));
                ordered_ids.push(id.to_owned());
            }
        }
    }

    let mut content_by_id: HashMap<String, &Value> = HashMap::new();
    let contents = streams_json["data"]["mediaContents"]
        .as_array()
        .ok_or("missing data.mediaContents array")?;
    for entry in contents {
        if let Some(id) = entry["id"].as_str() {
            content_by_id.insert(id.to_owned(), entry);
            if !meta_by_id.contains_key(id) {
                ordered_ids.push(id.to_owned());
            }
        }
    }

    let mut result = Vec::with_capacity(ordered_ids.len());
    for id in ordered_ids {
        let (label, declared_duration_secs) = meta_by_id
            .get(&id)
            .cloned()
            .unwrap_or_else(|| (format!("track:{id}"), None));
        let entry = content_by_id.get(&id).copied();
        let stream = entry.and_then(|e| e.get("stream"));
        let stream_v3 = entry.and_then(|e| e.get("streamV3"));
        result.push(CandidateMeta {
            id,
            label,
            declared_duration_secs,
            mid_url: stream.and_then(|s| s["mid"].as_str()).map(str::to_owned),
            high_url: stream.and_then(|s| s["high"].as_str()).map(str::to_owned),
            flac_url: stream.and_then(|s| s["flac"].as_str()).map(str::to_owned),
            hls_url: stream_v3.and_then(|s| s["hls"].as_str()).map(str::to_owned),
        });
    }
    Ok(result)
}

pub(crate) fn fetch_or_cache(
    client: &Client,
    url: &str,
    cache_path: &Path,
) -> Result<Vec<u8>, String> {
    if cache_path.exists() {
        return fs::read(cache_path)
            .map_err(|error| format!("read cached {}: {error}", cache_path.display()));
    }
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("download failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("download answered HTTP {}", response.status()));
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("read download body: {error}"))?
        .to_vec();
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create cache dir {}: {error}", parent.display()))?;
    }
    fs::write(cache_path, &bytes)
        .map_err(|error| format!("write cached {}: {error}", cache_path.display()))?;
    Ok(bytes)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(crate) fn inspect_hls_topology(
    client: &Client,
    master_url: &str,
) -> Result<LadderTopology, String> {
    let base = Url::parse(master_url).map_err(|error| format!("invalid HLS URL: {error}"))?;
    let master_text = fetch_text(client, &base)?;
    let master = MasterPlaylist::try_from(master_text.as_str())
        .map_err(|error| format!("parse master playlist: {error}"))?;

    let mut variants = Vec::new();
    for stream in &master.variant_streams {
        let (uri, bandwidth, codecs) = match stream {
            VariantStream::ExtXStreamInf {
                uri, stream_data, ..
            } => (
                uri.to_string(),
                stream_data.bandwidth(),
                stream_data
                    .codecs()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            ),
            VariantStream::ExtXIFrame { uri, .. } => (uri.to_string(), 0, String::new()),
        };
        let variant_url = base
            .join(&uri)
            .map_err(|error| format!("resolve variant `{uri}`: {error}"))?;
        let playlist_text = fetch_text(client, &variant_url)?;
        let playlist = playlist_text
            .parse::<MediaPlaylist>()
            .map_err(|error| format!("parse variant `{uri}`: {error}"))?;
        let segments = playlist.segments.values().count();
        let mut total_duration_secs = 0.0;
        let mut tail_duration_secs = 0.0;
        let mut has_map = false;
        let mut key_count = 0usize;
        for seg in playlist.segments.values() {
            let dur = seg.duration.duration().as_secs_f64();
            total_duration_secs += dur;
            tail_duration_secs = dur;
            if seg.map.is_some() {
                has_map = true;
            }
            key_count += seg.keys.iter().filter(|k| k.is_some()).count();
        }
        variants.push(VariantTopology {
            uri,
            bandwidth,
            codecs,
            segments,
            target_duration_secs: playlist.target_duration.as_secs(),
            total_duration_secs,
            tail_duration_secs,
            has_end_list: playlist.has_end_list,
            has_map,
            key_count,
        });
    }

    Ok(LadderTopology {
        master_url: master_url.to_owned(),
        variants,
    })
}

fn fetch_text(client: &Client, url: &Url) -> Result<String, String> {
    let response = client
        .get(url.clone())
        .send()
        .map_err(|error| format!("GET {url}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("GET {url} answered HTTP {}", response.status()));
    }
    response
        .text()
        .map_err(|error| format!("read text {url}: {error}"))
}
