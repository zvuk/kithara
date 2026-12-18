use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use aes::Aes128;
use cbc::{
    Encryptor,
    cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7},
};
use kithara_platform::time::{Duration, Instant};
use kithara_test_utils::kithara;
use reqwest::{
    StatusCode,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use tempfile::TempDir;
use url::Url;

use super::{HydrateError, KeyPolicy, Options, decrypt_bundle, flatten, hydrate};
use crate::{
    context::BuildContext,
    hls_manifest::Manifest,
    remote_file::{RemoteFileError, fetch_verified},
    store,
    transfer::{Deadline, ResumePolicy, TransferError, TransferRequest, build_client, download},
};

const KEY1: [u8; 16] = *b"0123456789abcdef";
const KEY2: [u8; 16] = *b"fedcba9876543210";
const IV1: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
const IV2: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
const MASTER_V1: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
const V1_PLAIN: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n";

#[derive(Clone)]
struct RecordedRequest {
    headers: String,
    path: String,
}

struct LoopbackServer {
    address: SocketAddr,
    handle: Option<JoinHandle<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
}

impl LoopbackServer {
    fn close(&mut self) -> Option<thread::Result<Vec<RecordedRequest>>> {
        let handle = self.handle.take()?;
        self.stop.store(true, Ordering::Release);
        drop(TcpStream::connect(self.address));
        Some(handle.join())
    }

    fn finish(mut self) -> Vec<RecordedRequest> {
        self.close().expect("server handle").expect("server thread")
    }

    fn serve(routes: Vec<(&'static str, u16, Vec<u8>)>) -> Self {
        let map: HashMap<&'static str, (u16, Vec<u8>)> =
            routes.into_iter().map(|(p, s, b)| (p, (s, b))).collect();
        Self::spawn_raw(move |stream, path, _| match map.get(path) {
            Some((200, body)) => write_http(stream, "200 OK", "", body),
            Some((401, body)) => write_http(stream, "401 Unauthorized", "", body),
            Some((500, body)) => write_http(stream, "500 Internal Server Error", "", body),
            Some((_, body)) => write_http(stream, "404 Not Found", "", body),
            None => write_http(stream, "404 Not Found", "", b"missing"),
        })
    }

    /// Serves requests while holding sockets open unless `handler` closes them,
    /// so simulated stalls block until the client read timeout fires.
    fn spawn_raw<F>(mut handler: F) -> Self
    where
        F: FnMut(&mut TcpStream, &str, &str) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let (mut open, mut recorded) = (Vec::new(), Vec::new());
            while let Ok((mut stream, _)) = listener.accept() {
                if signal.load(Ordering::Acquire) {
                    break;
                }
                let Some(head) = request_head(&mut stream) else {
                    continue;
                };
                let full_path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1));
                let path = full_path.and_then(|p| p.split('?').next()).unwrap_or("");
                let lower = head.to_ascii_lowercase();
                handler(&mut stream, path, &lower);
                recorded.push(RecordedRequest {
                    headers: lower,
                    path: path.to_owned(),
                });
                open.push(stream);
            }
            recorded
        });
        Self {
            address,
            handle: Some(handle),
            stop,
        }
    }

    fn url(&self, path: &str) -> Url {
        let path = path.strip_prefix('/').unwrap_or(path);
        Url::parse(&format!("http://{}/{path}", self.address)).expect("loopback URL")
    }

    fn vod(routes: Vec<(&'static str, Vec<u8>)>) -> Self {
        Self::serve(routes.into_iter().map(|(p, b)| (p, 200, b)).collect())
    }

    fn vod_v1(v1: &[u8], mut extra: Vec<(&'static str, Vec<u8>)>) -> Self {
        extra.extend([
            ("/master.m3u8", MASTER_V1.to_vec()),
            ("/v1.m3u8", v1.to_vec()),
        ]);
        Self::vod(extra)
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[derive(Clone, Copy)]
enum ReplyMode {
    AfterFirst,
    OnRange(&'static str),
}

fn stalling_server(first: &'static [u8], rest: &'static [u8], mode: ReplyMode) -> LoopbackServer {
    let mut served = 0usize;
    LoopbackServer::spawn_raw(move |stream, _, lower| {
        let asks = match mode {
            ReplyMode::AfterFirst => served > 0,
            ReplyMode::OnRange(needle) => lower.contains(needle),
        };
        served += 1;
        let _ = (
            stream.write_all(if asks { rest } else { first }),
            stream.flush(),
        );
    })
}

fn request_head(stream: &mut TcpStream) -> Option<String> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let (mut head, mut chunk) = (Vec::new(), [0_u8; 1024]);
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    String::from_utf8(head).ok()
}

fn opts() -> Options {
    Options {
        refresh: &["TEST_TOKEN"],
        stall: Duration::from_millis(150),
        timeout: Duration::from_secs(2),
        key: None,
    }
}

/// The `/hls/<id>.<ext>` route a hydrated resource is published under, computed
/// independently from the loader: the same stable identity primitive
/// `store::asset_id` the production `route` uses, but never derived from the
/// produced manifest. Keeping the extension explicit here means a regression in
/// `route` or `Kind::extension` still fails the assertion.
fn hls_route(url: &Url, extension: &str) -> String {
    format!(
        "/hls/{}.{extension}",
        store::asset_id("route", url.as_str())
    )
}

fn key_opts(allowed_origin: Url, pairs: &[(&'static str, &'static str)]) -> Options {
    let mut headers = HeaderMap::new();
    for &(name, value) in pairs {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    Options {
        refresh: &["TEST_TOKEN"],
        stall: Duration::from_secs(2),
        timeout: Duration::from_secs(5),
        key: Some(KeyPolicy {
            allowed_origin,
            headers,
            processor: Box::new(Ok),
        }),
    }
}

fn transfer_timed(
    url: &Url,
    stall_ms: u64,
    timeout_ms: u64,
    resume: ResumePolicy,
) -> Result<(Vec<u8>, u64), TransferError> {
    let client = build_client(url, Duration::from_millis(stall_ms), true).expect("client");
    let deadline = Deadline::new(Duration::from_millis(timeout_ms));
    let headers = HeaderMap::new();
    download(&TransferRequest {
        client: &client,
        deadline,
        headers: &headers,
        observer: None,
        refresh: &[],
        resume,
        url,
    })
}

fn transfer(url: &Url, resume: ResumePolicy) -> Result<(Vec<u8>, u64), TransferError> {
    transfer_timed(url, 120, 3_000, resume)
}

fn hydrate_ok(id: &str, url: &Url, o: &Options) -> (TempDir, Vec<u8>) {
    let dir = TempDir::new().expect("temp");
    let bytes = hydrate(&BuildContext::new(dir.path(), id), url, o).expect("hydrate");
    (dir, bytes)
}

fn hydrate_err(id: &str, url: &Url, o: &Options) -> HydrateError {
    let dir = TempDir::new().expect("temp");
    hydrate(&BuildContext::new(dir.path(), id), url, o).expect_err("hydrate error")
}

fn manifest(bytes: &[u8]) -> Manifest {
    toml::from_str(std::str::from_utf8(bytes).expect("manifest UTF-8")).expect("manifest TOML")
}

fn decrypt_err_unchanged(dir: &Path, drm: &[u8]) -> HydrateError {
    let before = std::fs::read_dir(dir).expect("dir").count();
    let err = decrypt_bundle(&BuildContext::new(dir, "plain"), drm).expect_err("decrypt error");
    assert_eq!(std::fs::read_dir(dir).expect("dir").count(), before);
    err
}

fn mp4_file(m: &Manifest) -> &str {
    &m.resources
        .iter()
        .find(|r| r.content_type == "audio/mp4")
        .expect("audio/mp4 resource")
        .file
}

fn mp4s(dir: &Path, m: &Manifest) -> Vec<Vec<u8>> {
    m.resources
        .iter()
        .filter(|r| r.content_type == "audio/mp4")
        .map(|r| std::fs::read(dir.join(&r.file)).expect("read stored media"))
        .collect()
}

fn resource_file<'a>(m: &'a Manifest, route: &str) -> &'a str {
    &m.resources
        .iter()
        .find(|r| r.route == route)
        .expect("resource by route")
        .file
}

fn aes_cbc(key: [u8; 16], iv: [u8; 16], plain: &[u8]) -> Vec<u8> {
    let mut out = vec![0; plain.len() + 16];
    out[..plain.len()].copy_from_slice(plain);
    Encryptor::<Aes128>::new((&key).into(), (&iv).into())
        .encrypt_padded::<Pkcs7>(&mut out, plain.len())
        .expect("one padding block reserved")
        .to_vec()
}

fn write_http(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let mut reply = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    let _ = stream.write_all(&reply);
    let _ = stream.flush();
}

fn write_206(stream: &mut TcpStream, headers: &str, body: &[u8]) {
    write_http(stream, "206 Partial Content", headers, body);
}

fn write_stall(stream: &mut TcpStream, headers: &str, total: usize, prefix: &[u8]) {
    let mut head =
        format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{headers}\r\n").into_bytes();
    head.extend_from_slice(prefix);
    let _ = stream.write_all(&head);
    let _ = stream.flush();
}

fn all_playlists(dir: &Path, m: &Manifest) -> Vec<String> {
    m.resources
        .iter()
        .filter(|r| r.content_type == "application/vnd.apple.mpegurl")
        .map(|r| std::fs::read_to_string(dir.join(&r.file)).expect("playlist"))
        .collect()
}

fn key_v1(uri: &str, extra: &str, seg: &str) -> Vec<u8> {
    format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"{uri}\",IV=0x00000000000000000000000000000001\n\
         {extra}#EXTINF:4,\n{seg}\n#EXT-X-ENDLIST\n"
    )
    .into_bytes()
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TailOutcome {
    Complete,
    Reject416,
}

#[kithara::test(native, flash(false))]
fn flatten_decrypts_the_widest_variant_in_playlist_order() {
    let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nlow.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=128000\nhigh.m3u8\n";
    let high = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";
    // OpenSSL AES-128-CBC/PKCS7 vectors keep the inputs independent of aes_cbc.
    let srv = LoopbackServer::vod(vec![
        ("/master.m3u8", master.to_vec()),
        ("/high.m3u8", high.to_vec()),
        ("/key.bin", KEY1.to_vec()),
        (
            "/init.mp4",
            b"\x48\xab\x79\x2e\x23\x31\xa7\x05\x0d\xbc\x55\xca\x73\x67\x05\x0b".to_vec(),
        ),
        (
            "/one.m4s",
            b"\x36\x20\xcd\x73\xdc\x2c\xac\xe0\xe8\x81\xb1\xf2\xe2\xd5\x7c\x63".to_vec(),
        ),
        (
            "/two.m4s",
            b"\xec\x84\xc1\x8b\xdb\x4d\xd0\x41\xef\x43\x55\xaa\xe7\x79\xf1\xc4".to_vec(),
        ),
    ]);
    let bytes = flatten(&srv.url("master.m3u8"), &opts()).expect("flatten VOD");
    let reqs = srv.finish();
    assert_eq!(bytes, b"initonetwo");
    assert!(reqs.iter().all(|r| r.path != "/low.m3u8"));
    assert_eq!(reqs.iter().filter(|r| r.path == "/key.bin").count(), 1);
}

#[kithara::test(native, flash(false))]
fn remote_file_rejects_truncation_corruption_and_missing_content() {
    const DIGEST_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    let srv = LoopbackServer::serve(vec![
        ("/valid", 200, b"abc".to_vec()),
        ("/short", 200, b"ab".to_vec()),
        ("/corrupt", 200, b"bad".to_vec()),
        ("/missing", 404, b"missing".to_vec()),
    ]);
    let d = Duration::from_secs(2);
    let fetch = |p| fetch_verified(&srv.url(p), DIGEST_ABC, 3, d, d);
    assert_eq!(fetch("valid").expect("verified bytes"), b"abc");
    assert!(matches!(
        fetch("short"),
        Err(RemoteFileError::Length {
            expected: 3,
            received: 2,
            ..
        })
    ));
    assert!(matches!(
        fetch("corrupt"),
        Err(RemoteFileError::Digest { .. })
    ));
    assert!(matches!(fetch("missing"), Err(RemoteFileError::Fetch(_))));
    assert_eq!(srv.finish().len(), 4);
}

#[kithara::test(native, flash(false), timeout(Long))]
#[case::resumes_range(
    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc",
    b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef",
    ReplyMode::OnRange("range: bytes=3-")
)]
#[case::retries_unanswered(
    b"",
    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
    ReplyMode::AfterFirst
)]
fn remote_file_recovers_after_stall_or_silence(
    #[case] first: &'static [u8],
    #[case] rest: &'static [u8],
    #[case] mode: ReplyMode,
) {
    const DIGEST_ABCDEF: &str = "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721";

    let srv = stalling_server(first, rest, mode);
    let bytes = fetch_verified(
        &srv.url("track"),
        DIGEST_ABCDEF,
        6,
        Duration::from_secs(10),
        Duration::from_millis(200),
    )
    .expect("recovered");
    assert_eq!(bytes, b"abcdef");
    let reqs = srv.finish();
    assert!(reqs.len() >= 2);
    assert_eq!(
        reqs.iter().any(|r| r.headers.contains("range: bytes=3-")),
        matches!(mode, ReplyMode::OnRange(_))
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_sends_account_headers_only_to_keyserver_origin() {
    let ks = LoopbackServer::vod(vec![("/key.bin", KEY1.to_vec())]);
    let ks_url = ks.url("/");
    let v1 = key_v1(
        &format!("{ks_url}key.bin"),
        "#EXT-X-MAP:URI=\"init.mp4\"\n",
        "seg.m4s",
    );
    let cdn = LoopbackServer::vod_v1(
        &v1,
        vec![
            ("/init.mp4", aes_cbc(KEY1, IV1, b"init-bytes")),
            ("/seg.m4s", aes_cbc(KEY1, IV1, b"seg-bytes")),
        ],
    );
    let hdrs = [
        ("x-auth-token", "secret-auth"),
        ("x-sp-zv", "secret-sp"),
        ("x-encrypted-key", "aaaaaaaa"),
    ];
    let _ = hydrate_ok("scoped", &cdn.url("master.m3u8"), &key_opts(ks_url, &hdrs));
    let (cdn_reqs, key_reqs) = (cdn.finish(), ks.finish());
    assert_eq!((cdn_reqs.len(), key_reqs.len()), (4, 1));
    for (name, val) in hdrs {
        assert!(cdn_reqs.iter().all(|r| !r.headers.contains(name)));
        assert!(key_reqs[0].headers.contains(&format!("{name}: {val}")));
    }
}

#[kithara::test(native, flash(false))]
fn hydrate_rejects_keyserver_redirect_without_following() {
    let sink = LoopbackServer::vod(vec![("/stolen-key", KEY1.to_vec())]);
    let loc = format!("Location: {}\r\n", sink.url("stolen-key"));
    let ks = LoopbackServer::spawn_raw(move |s, _, _| write_http(s, "302 Found", &loc, b""));
    let ks_url = ks.url("key.bin");
    let cdn = LoopbackServer::vod_v1(&key_v1(ks_url.as_str(), "", "seg.m4s"), vec![]);
    let o = key_opts(ks_url, &[("x-auth-token", "secret")]);
    let err = hydrate_err("redir", &cdn.url("master.m3u8"), &o);
    assert!(sink.finish().is_empty(), "redirect target contacted");
    let _ = (ks.finish(), cdn.finish());
    assert!(
        matches!(
            err,
            HydrateError::KeyRedirect {
                status: StatusCode::FOUND,
                ..
            }
        ),
        "{err}"
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_rejects_key_url_with_wrong_origin_or_http_downgrade() {
    let allowed = Url::parse("https://zvuk.com").expect("origin URL");
    for uri in [
        "http://zvuk.com/keyserver/api/v1/key",
        "https://attacker.invalid/keyserver/api/v1/key",
        "https://user:pass@zvuk.com/keyserver/api/v1/key",
        "https://user@zvuk.com/keyserver/api/v1/key",
        "blob:https://zvuk.com/keyserver/api/v1/key",
        "https://zvuk.com:8443/keyserver/api/v1/key",
    ] {
        let srv = LoopbackServer::vod_v1(&key_v1(uri, "", "seg.m4s"), vec![]);
        let opts = key_opts(allowed.clone(), &[]);
        let err = hydrate_err("origin", &srv.url("master.m3u8"), &opts);
        let _ = srv.finish();
        assert!(
            matches!(err, HydrateError::KeyOrigin { .. }),
            "{uri}: {err}"
        );
    }
}

#[kithara::test(native, flash(false))]
#[case::complete(TailOutcome::Complete)]
#[case::incomplete_tail(TailOutcome::Reject416)]
fn transfer_assembles_multiple_partial_206_ranges_and_rejects_incomplete_tail(
    #[case] out: TailOutcome,
) {
    let srv = LoopbackServer::spawn_raw(move |s, _, lower| {
        if lower.contains("range: bytes=5-") && out == TailOutcome::Complete {
            write_206(s, "Content-Range: bytes 5-5/6\r\n", b"f");
        } else if lower.contains("range: bytes=5-") {
            write_http(s, "416 Range Not Satisfiable", "", b"");
        } else if lower.contains("range: bytes=3-") {
            write_206(s, "Content-Range: bytes 3-4/6\r\n", b"de");
        } else {
            write_stall(s, "", 6, b"abc");
        }
    });
    let res = transfer(&srv.url("part"), ResumePolicy::Verified);
    let _ = srv.finish();
    match out {
        TailOutcome::Complete => assert_eq!(res.expect("206"), (b"abcdef".to_vec(), 3)),
        TailOutcome::Reject416 => {
            assert!(matches!(res, Err(TransferError::Status { .. })), "{res:?}");
        }
    }
}

#[kithara::test(native, flash(false))]
#[case::changed_etag("ETag: \"v1\"\r\n", "ETag: \"v2\"\r\nContent-Range: bytes 3-5/6\r\n")]
#[case::changed_total("", "Content-Range: bytes 3-5/8\r\n")]
fn transfer_rejects_changed_etag_or_total_across_resume(
    #[case] init_hdr: &'static str,
    #[case] resume_hdr: &'static str,
) {
    let srv = LoopbackServer::spawn_raw(move |s, _, lower| {
        if lower.contains("range: bytes=3-") {
            if !init_hdr.is_empty() {
                assert!(lower.contains("if-range: \"v1\""), "{lower}");
            }
            write_206(s, resume_hdr, b"def");
        } else {
            write_stall(s, init_hdr, 6, b"abc");
        }
    });
    let err = transfer(&srv.url("changed"), ResumePolicy::Verified).expect_err("changed");
    let _ = srv.finish();
    assert!(matches!(err, TransferError::Changed { .. }), "{err}");
}

#[kithara::test(native, flash(false), timeout(Long))]
fn transfer_completes_slow_progressing_non_resumable_body_longer_than_stall() {
    let srv = LoopbackServer::spawn_raw(|s, _, _| {
        write_stall(s, "", 28, b"");
        for chunk in [
            b"aaaa", b"bbbb", b"cccc", b"dddd", b"eeee", b"ffff", b"gggg",
        ] {
            kithara_platform::thread::sleep(Duration::from_millis(75));
            let _ = (s.write_all(chunk), s.flush());
        }
    });
    let (bytes, reqs) =
        transfer_timed(&srv.url("slow"), 400, 5_000, ResumePolicy::None).expect("slow");
    let _ = srv.finish();
    assert_eq!((bytes, reqs), (b"aaaabbbbccccddddeeeeffffgggg".to_vec(), 1));
}

#[kithara::test(native, flash(false))]
fn decrypt_bundle_and_flatten_use_map_key_and_iv_when_segment_key_changes() {
    let v1 = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key_map.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key_seg.bin\",IV=0x00000000000000000000000000000002\n\
        #EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";
    let srv = LoopbackServer::vod_v1(
        v1,
        vec![
            ("/key_map.bin", KEY1.to_vec()),
            ("/key_seg.bin", KEY2.to_vec()),
            ("/init.mp4", aes_cbc(KEY1, IV1, b"init")),
            ("/one.m4s", aes_cbc(KEY2, IV2, b"one")),
        ],
    );
    let master = srv.url("master.m3u8");
    assert_eq!(flatten(&master, &opts()).expect("flatten"), b"initone");

    let (dir, drm) = hydrate_ok("drm", &master, &opts());
    drop(srv.finish());

    let plain = decrypt_bundle(&BuildContext::new(dir.path(), "plain"), &drm).expect("decrypt");
    let stored = mp4s(dir.path(), &manifest(&plain));
    assert!(stored.contains(&b"init".to_vec()) && stored.contains(&b"one".to_vec()));
}

#[derive(Clone, Copy)]
enum MapReject {
    MissingIv,
    ConflictingCipher,
}

/// Hydration drives blocking loopback HTTP transfers on OS threads.
#[kithara::test(native, flash(false))]
#[case::segment_key(false, KEY2, false)]
#[case::map_key(true, KEY2, false)]
#[case::segment_padding(false, KEY1, true)]
#[case::map_padding(true, KEY1, true)]
fn hydrate_rejects_invalid_ciphertext_before_storing_any_resources(
    #[case] invalid_map: bool,
    #[case] fetched_key: [u8; 16],
    #[case] corrupt_padding: bool,
) {
    let v1 = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"map.key\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"seg.key\",IV=0x00000000000000000000000000000002\n\
        #EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";
    let mut init = aes_cbc(KEY1, IV1, b"sixteen-byte-map");
    let mut segment = aes_cbc(KEY1, IV2, b"sixteen-byte-seg");
    let (map_key, segment_key, invalid_url) = if invalid_map {
        (fetched_key, KEY1, "init.mp4")
    } else {
        (KEY1, fetched_key, "one.m4s")
    };
    if corrupt_padding {
        let bytes = if invalid_map { &mut init } else { &mut segment };
        // Changing the preceding block makes the final PKCS7 byte zero.
        bytes[15] ^= 16;
    }
    let srv = LoopbackServer::vod_v1(
        v1,
        vec![
            ("/map.key", map_key.to_vec()),
            ("/seg.key", segment_key.to_vec()),
            ("/init.mp4", init),
            ("/one.m4s", segment),
        ],
    );
    let dir = TempDir::new().expect("temp");
    let err = hydrate(
        &BuildContext::new(dir.path(), "drm"),
        &srv.url("master.m3u8"),
        &opts(),
    )
    .expect_err("invalid ciphertext must not hydrate");
    assert!(matches!(err, HydrateError::Decrypt { .. }), "{err}");
    assert!(err.to_string().contains(invalid_url), "{err}");
    assert_eq!(std::fs::read_dir(dir.path()).expect("store").count(), 0);
}

/// Hydration drives blocking loopback HTTP transfers on OS threads.
#[kithara::test(native, flash(false))]
#[case::segment_valid(false, "16@3", true)]
#[case::map_valid(true, "16@3", true)]
#[case::segment_unaligned(false, "15@3", false)]
#[case::map_unaligned(true, "15@3", false)]
#[case::segment_out_of_bounds(false, "16@20", false)]
#[case::map_out_of_bounds(true, "16@20", false)]
#[case::empty(false, "0@3", false)]
fn hydrate_validates_encrypted_byte_ranges_before_storing(
    #[case] map: bool,
    #[case] range: &str,
    #[case] valid: bool,
) {
    let extra = if map {
        format!("#EXT-X-MAP:URI=\"part.mp4\",BYTERANGE=\"{range}\"\n")
    } else {
        format!("#EXT-X-BYTERANGE:{range}\n")
    };
    let v1 = key_v1("key.bin", &extra, if map { "one.m4s" } else { "part.mp4" });
    let part = [
        b"pre".to_vec(),
        aes_cbc(KEY1, IV1, b"part"),
        b"end".to_vec(),
    ]
    .concat();
    let srv = LoopbackServer::vod_v1(
        &v1,
        vec![
            ("/key.bin", KEY1.to_vec()),
            ("/part.mp4", part.clone()),
            ("/one.m4s", aes_cbc(KEY1, IV1, b"one")),
        ],
    );
    let dir = TempDir::new().expect("temp");
    let result = hydrate(
        &BuildContext::new(dir.path(), "drm"),
        &srv.url("master.m3u8"),
        &opts(),
    );
    if valid {
        let bundle = manifest(&result.expect("valid encrypted range hydrates"));
        let route = hls_route(&srv.url("part.mp4"), "mp4");
        assert_eq!(
            std::fs::read(dir.path().join(resource_file(&bundle, &route))).expect("stored media"),
            part
        );
    } else {
        let err = result.expect_err("invalid encrypted range must not hydrate");
        assert!(matches!(err, HydrateError::Decrypt { .. }), "{err}");
        assert_eq!(std::fs::read_dir(dir.path()).expect("store").count(), 0);
    }
}

#[kithara::test(native, flash(false))]
#[case::initial_missing_iv(
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
      #EXT-X-KEY:METHOD=AES-128,URI=\"k1.bin\"\n\
      #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n",
    MapReject::MissingIv
)]
#[case::repeated_missing_iv(
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
      #EXT-X-KEY:METHOD=AES-128,URI=\"k1.bin\",IV=0x00000000000000000000000000000001\n\
      #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n\
      #EXT-X-KEY:METHOD=AES-128,URI=\"k2.bin\"\n\
      #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n",
    MapReject::MissingIv
)]
#[case::repeated_conflicting_key(
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
      #EXT-X-KEY:METHOD=AES-128,URI=\"k1.bin\",IV=0x00000000000000000000000000000001\n\
      #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n\
      #EXT-X-KEY:METHOD=AES-128,URI=\"k2.bin\",IV=0x00000000000000000000000000000002\n\
      #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n",
    MapReject::ConflictingCipher
)]
fn decrypt_bundle_and_flatten_reject_invalid_map_cipher(
    #[case] v1: &'static [u8],
    #[case] expected: MapReject,
) {
    let srv = LoopbackServer::vod_v1(
        v1,
        vec![
            ("/k1.bin", KEY1.to_vec()),
            ("/k2.bin", KEY2.to_vec()),
            ("/init.mp4", aes_cbc(KEY1, IV1, b"init")),
            ("/one.m4s", aes_cbc(KEY1, IV1, b"one")),
            ("/two.m4s", aes_cbc(KEY2, IV2, b"two")),
            (
                "/valid-master.m3u8",
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nvalid.m3u8\n".to_vec(),
            ),
            (
                "/valid.m3u8",
                key_v1("k1.bin", "#EXT-X-MAP:URI=\"init.mp4\"\n", "one.m4s"),
            ),
        ],
    );
    let url = srv.url("master.m3u8");
    let _ = hydrate_err("drm", &url, &opts());
    let (drm_dir, drm) = hydrate_ok("drm", &srv.url("valid-master.m3u8"), &opts());
    let parsed = hls_m3u8::MediaPlaylist::try_from(std::str::from_utf8(v1).expect("UTF-8"))
        .expect("invalid cipher playlist still parses")
        .into_owned();
    let rewritten = super::render_media_playlist(&parsed, Some(&srv.url("v1.m3u8")))
        .expect("rewrite malformed cipher metadata");
    let variant_route = hls_route(&srv.url("valid.m3u8"), "m3u8");
    std::fs::write(
        drm_dir
            .path()
            .join(resource_file(&manifest(&drm), &variant_route)),
        rewritten,
    )
    .expect("corrupt stored playlist to exercise the offline decoder");
    let flat_err = flatten(&url, &opts()).expect_err("flatten must fail");
    drop(srv.finish());

    let dec_err = decrypt_err_unchanged(drm_dir.path(), &drm);
    for err in [flat_err, dec_err] {
        match (expected, &err) {
            (MapReject::MissingIv, HydrateError::MissingMapIv { .. })
            | (MapReject::ConflictingCipher, HydrateError::ConflictingCipher { .. }) => {}
            _ => panic!("unexpected error: {err}"),
        }
    }
}

#[kithara::test(native, flash(false))]
fn hydrate_drm_preserves_multi_byterange_segments_sharing_uri_and_decrypt_bundle_rejects_plain() {
    let v1 = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-BYTERANGE:16@0\n#EXTINF:4,\nshared.m4s\n\
        #EXT-X-BYTERANGE:16\n#EXTINF:4,\nshared.m4s\n#EXT-X-ENDLIST\n";
    let srv = LoopbackServer::vod_v1(
        v1,
        vec![
            ("/key.bin", KEY1.to_vec()),
            (
                "/shared.m4s",
                [
                    aes_cbc(KEY1, 7_u128.to_be_bytes(), b"first"),
                    aes_cbc(KEY1, 8_u128.to_be_bytes(), b"second"),
                ]
                .concat(),
            ),
        ],
    );
    let (drm_dir, drm_bytes) = hydrate_ok("drm", &srv.url("master.m3u8"), &opts());
    drop(srv.finish());

    let drm = manifest(&drm_bytes);
    let variants: Vec<_> = drm
        .resources
        .iter()
        .filter(|r| r.content_type == "application/vnd.apple.mpegurl" && r.route != drm.master)
        .map(|r| std::fs::read_to_string(drm_dir.path().join(&r.file)).expect("variant"))
        .collect();
    assert_eq!(variants.len(), 1);
    assert!(variants[0].contains("#EXT-X-BYTERANGE:16@0"));
    assert!(variants[0].contains("#EXT-X-BYTERANGE:16@16"));

    let err = decrypt_err_unchanged(drm_dir.path(), &drm_bytes);
    assert!(
        matches!(err, HydrateError::UnsupportedPlainByteRange { .. }),
        "{err}"
    );
}

#[kithara::test(native, flash(false))]
fn downloads_rewrites_and_deduplicates_a_complete_vod() {
    let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=128000\nv2.m3u8\n";
    let v1 = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-BYTERANGE:16@0\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";
    let v2 = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";
    let init = aes_cbc(KEY1, IV1, b"init");
    let one = [aes_cbc(KEY1, IV1, b"one"), b"-full-resource".to_vec()].concat();
    let two = aes_cbc(KEY1, IV1, b"two");
    let srv = LoopbackServer::vod(vec![
        ("/master.m3u8", master.to_vec()),
        ("/v1.m3u8", v1.to_vec()),
        ("/v2.m3u8", v2.to_vec()),
        ("/init.mp4", init.clone()),
        ("/key.bin", KEY1.to_vec()),
        ("/one.m4s", one.clone()),
        ("/two.m4s", two.clone()),
    ]);
    let origin = srv.url("master.m3u8");
    // Route identities are computed from the same test origin URL, never read
    // back off the produced manifest or a different ephemeral port.
    let route_key = hls_route(&srv.url("key.bin"), "key");
    let route_init = hls_route(&srv.url("init.mp4"), "mp4");
    let route_one = hls_route(&srv.url("one.m4s"), "m4s");
    let route_two = hls_route(&srv.url("two.m4s"), "m4s");
    let route_v1 = hls_route(&srv.url("v1.m3u8"), "m3u8");
    let route_v2 = hls_route(&srv.url("v2.m3u8"), "m3u8");
    const MASTER_ROUTE: &str = "/hls/master.m3u8";

    let (temp, bytes) = hydrate_ok("bundle", &origin, &opts());
    let m = manifest(&bytes);
    let reqs = srv.finish();

    // Manifest order: resources are sorted by route, with the master last.
    let mut expected_routes = vec![
        route_key.clone(),
        route_init.clone(),
        route_one.clone(),
        route_two.clone(),
        route_v1.clone(),
        route_v2.clone(),
        MASTER_ROUTE.to_owned(),
    ];
    expected_routes.sort();
    let actual_routes: Vec<String> = m.resources.iter().map(|r| r.route.clone()).collect();
    assert_eq!(actual_routes, expected_routes);
    assert_eq!(m.master, MASTER_ROUTE);

    // Complete rewritten master bytes: variant URIs replaced by their routes.
    let expected_master = format!(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\n{route_v1}\n\
         #EXT-X-STREAM-INF:BANDWIDTH=128000\n{route_v2}\n"
    );
    let stored_master =
        std::fs::read_to_string(temp.path().join(resource_file(&m, MASTER_ROUTE))).expect("master");
    assert_eq!(stored_master, expected_master);

    let stored_v1 = std::fs::read_to_string(temp.path().join(resource_file(&m, &route_v1)))
        .expect("v1 playlist");
    let expected_v1 = format!(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"{route_key}\",IV=0x00000000000000000000000000000001\n\
         #EXT-X-MAP:URI=\"{route_init}\"\n#EXT-X-BYTERANGE:16@0\n\
         #EXTINF:4,\n{route_one}\n#EXT-X-ENDLIST\n"
    );
    assert_eq!(stored_v1, expected_v1);

    let stored_v2 = std::fs::read_to_string(temp.path().join(resource_file(&m, &route_v2)))
        .expect("v2 playlist");
    let expected_v2 = format!(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"{route_key}\",IV=0x00000000000000000000000000000001\n\
         #EXT-X-MAP:URI=\"{route_init}\"\n#EXTINF:4,\n{route_two}\n#EXT-X-ENDLIST\n"
    );
    assert_eq!(stored_v2, expected_v2);

    // Stored key and media bytes are the exact fetched payloads.
    assert_eq!(
        std::fs::read(temp.path().join(resource_file(&m, &route_key))).expect("key"),
        KEY1
    );
    let mut media: Vec<(String, Vec<u8>)> = m
        .resources
        .iter()
        .filter(|r| r.content_type == "audio/mp4")
        .map(|r| {
            let bytes = std::fs::read(temp.path().join(&r.file)).expect("media");
            (r.route.clone(), bytes)
        })
        .collect();
    media.sort();
    let mut expected_media = vec![(route_init, init), (route_one, one), (route_two, two)];
    expected_media.sort();
    assert_eq!(media, expected_media);

    // Deduplication: each of the seven resources is fetched exactly once.
    let mut paths: Vec<&str> = reqs.iter().map(|r| r.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            "/init.mp4",
            "/key.bin",
            "/master.m3u8",
            "/one.m4s",
            "/two.m4s",
            "/v1.m3u8",
            "/v2.m3u8",
        ]
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_then_decrypt_bundle_derives_plain_without_second_download() {
    let master = b"#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    let v1 = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";
    let srv = LoopbackServer::vod(vec![
        ("/master.m3u8", master.to_vec()),
        ("/v1.m3u8", v1.to_vec()),
        ("/key.bin", KEY1.to_vec()),
        ("/init.mp4", aes_cbc(KEY1, IV1, b"init")),
        ("/one.m4s", aes_cbc(KEY1, IV1, b"one")),
        ("/two.m4s", aes_cbc(KEY1, 8_u128.to_be_bytes(), b"two")),
    ]);
    let (dir, drm_bytes) = hydrate_ok("drm", &srv.url("master.m3u8"), &opts());
    drop(srv.finish());

    let plain_bytes =
        decrypt_bundle(&BuildContext::new(dir.path(), "plain"), &drm_bytes).expect("derive plain");
    let (drm, plain) = (manifest(&drm_bytes), manifest(&plain_bytes));
    assert!(drm.resources.iter().any(|r| r.file.ends_with(".key")));
    assert!(
        plain
            .resources
            .iter()
            .all(|r| !r.route.ends_with(".key") && !r.file.ends_with(".key"))
    );
    assert_eq!(plain.resources.len(), 5);
    for text in all_playlists(dir.path(), &plain) {
        assert!(
            !text.contains("#EXT-X-KEY")
                && !text.contains("#EXT-X-SESSION-KEY")
                && !text.contains("key.bin")
        );
    }
    let (plain_mp4, drm_mp4) = (mp4s(dir.path(), &plain), mp4s(dir.path(), &drm));
    assert_eq!((plain_mp4.len(), drm_mp4.len()), (3, 3));
    assert!(plain_mp4.iter().zip(drm_mp4.iter()).all(|(a, b)| a != b));
    for exp in [b"init".as_slice(), b"one".as_slice(), b"two".as_slice()] {
        assert!(plain_mp4.iter().any(|item| item == exp));
    }
}

#[kithara::test(native, flash(false))]
fn rehydrating_changed_bytes_into_same_store_writes_new_child_entries() {
    let s1 = LoopbackServer::vod_v1(V1_PLAIN, vec![("/seg.m4s", b"first-edition".to_vec())]);
    let s2 = LoopbackServer::vod_v1(V1_PLAIN, vec![("/seg.m4s", b"second-edition".to_vec())]);
    let dir = TempDir::new().expect("temp");
    let h = |u| {
        manifest(&hydrate(&BuildContext::new(dir.path(), "same"), u, &opts()).expect("hydrate"))
    };
    let (m1, m2) = (h(&s1.url("master.m3u8")), h(&s2.url("master.m3u8")));
    let _ = (s1.finish(), s2.finish());
    let (f1, f2) = (mp4_file(&m1), mp4_file(&m2));
    assert_ne!(f1, f2);
    assert_eq!(
        std::fs::read(dir.path().join(f2)).expect("v2"),
        b"second-edition"
    );
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SegResumeMode {
    StrongEtag,
    NoValidator,
}

#[kithara::test(native, flash(false), timeout(Long))]
#[case::strong_etag(
    "ETag: \"seg-v1\"\r\n",
    "\"seg-v1\"",
    SegResumeMode::StrongEtag,
    b"abcdef"
)]
#[case::strong_etag_omitted_last_modified(
    "ETag: \"seg-v1\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
    "\"seg-v1\"",
    SegResumeMode::StrongEtag,
    b"abcdef"
)]
#[case::obs_text_etag(
    "ETag: \"seg-\u{00e9}\"\r\n",
    "\"seg-\u{00e9}\"",
    SegResumeMode::StrongEtag,
    b"abcdef"
)]
#[case::no_validator("", "", SegResumeMode::NoValidator, b"ABCDEF")]
#[case::weak_etag("ETag: W/\"v1\"\r\n", "", SegResumeMode::NoValidator, b"ABCDEF")]
#[case::unquoted_etag("ETag: v1\r\n", "", SegResumeMode::NoValidator, b"ABCDEF")]
#[case::last_modified(
    "Last-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
    "",
    SegResumeMode::NoValidator,
    b"ABCDEF"
)]
fn hydrate_media_resume_requires_strong_etag(
    #[case] init_hdr: &'static str,
    #[case] expected_etag: &'static str,
    #[case] mode: SegResumeMode,
    #[case] expected: &'static [u8],
) {
    let mut attempts = 0usize;
    let srv = LoopbackServer::spawn_raw(move |s, path, lower| match path {
        "/master.m3u8" => write_http(s, "200 OK", "", MASTER_V1),
        "/v1.m3u8" => write_http(s, "200 OK", "", V1_PLAIN),
        "/seg.m4s" if mode == SegResumeMode::StrongEtag && lower.contains("range: bytes=3-") => {
            assert!(
                lower.contains(&format!("if-range: {expected_etag}")),
                "{lower}"
            );
            write_206(
                s,
                &format!("ETag: {expected_etag}\r\nContent-Range: bytes 3-5/6\r\n"),
                b"def",
            );
        }
        "/seg.m4s" => {
            assert!(!lower.contains("range:"), "unexpected Range: {lower}");
            attempts += 1;
            if attempts == 1 {
                write_stall(s, init_hdr, 6, b"abc");
            } else {
                write_http(s, "200 OK", init_hdr, b"ABCDEF");
            }
        }
        _ => write_http(s, "404 Not Found", "", b""),
    });
    let (dir, bytes) = hydrate_ok("resume", &srv.url("master.m3u8"), &opts());
    let reqs = srv.finish();
    let m = manifest(&bytes);
    assert_eq!(m.resources.len(), 3);
    assert_eq!(mp4s(dir.path(), &m), vec![expected.to_vec()]);
    let seg_reqs: Vec<_> = reqs.iter().filter(|r| r.path == "/seg.m4s").collect();
    assert_eq!(seg_reqs.len(), 2);
    assert_eq!(
        seg_reqs[1].headers.contains("range: bytes=3-"),
        mode == SegResumeMode::StrongEtag
    );
}

#[derive(Clone, Copy)]
enum IncompatibleResume {
    Fresh200,
    ChangedEtag206,
    Overflow206,
}

#[kithara::test(native, flash(false))]
#[case::fresh_200(IncompatibleResume::Fresh200, 2)]
#[case::changed_etag_206(IncompatibleResume::ChangedEtag206, 3)]
#[case::overflow_206(IncompatibleResume::Overflow206, 3)]
fn validated_resume_handles_200_and_restarts_incompatible_206(
    #[case] mode: IncompatibleResume,
    #[case] expected_requests: u64,
) {
    let mut attempts = 0usize;
    let srv = LoopbackServer::spawn_raw(move |s, _, lower| {
        attempts += 1;
        if lower.contains("range: bytes=3-") {
            match mode {
                IncompatibleResume::Fresh200 => {
                    write_http(s, "200 OK", "ETag: \"v2\"\r\n", b"NEWNEW");
                }
                IncompatibleResume::ChangedEtag206 => {
                    write_206(s, "ETag: \"v2\"\r\nContent-Range: bytes 3-5/6\r\n", b"old");
                }
                IncompatibleResume::Overflow206 => {
                    let _ = s.write_all(
                        b"HTTP/1.1 206 Partial Content\r\n\
                          ETag: \"v1\"\r\nContent-Range: bytes 3-5/6\r\n\
                          Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                          4\r\ndefg\r\n0\r\n\r\n",
                    );
                    let _ = s.flush();
                }
            }
        } else if attempts == 1 {
            write_stall(s, "ETag: \"v1\"\r\n", 6, b"abc");
        } else {
            write_http(s, "200 OK", "ETag: \"v2\"\r\n", b"NEWNEW");
        }
    });
    let res = transfer(&srv.url("compat"), ResumePolicy::Validated).expect("recover");
    let _ = srv.finish();
    assert_eq!(res, (b"NEWNEW".to_vec(), expected_requests));
}

#[kithara::test(native, flash(false))]
fn validated_without_validator_restarts_on_early_eof_disconnect() {
    let mut attempts = 0usize;
    let srv = LoopbackServer::spawn_raw(move |s, _, lower| {
        assert!(!lower.contains("range:"), "unexpected Range: {lower}");
        attempts += 1;
        if attempts == 1 {
            write_stall(s, "", 6, b"abc");
            let _ = s.shutdown(Shutdown::Both);
        } else {
            write_http(s, "200 OK", "", b"ABCDEF");
        }
    });
    let res = transfer(&srv.url("eof"), ResumePolicy::Validated).expect("early EOF restarts");
    let _ = srv.finish();
    assert_eq!(res, (b"ABCDEF".to_vec(), 2));
}

#[kithara::test(native, flash(false))]
#[case::verified(ResumePolicy::Verified)]
#[case::validated(ResumePolicy::Validated)]
fn redirect_target_change_on_resume_fails_verified_and_restarts_validated(
    #[case] policy: ResumePolicy,
) {
    let mut hops = 0usize;
    let mirror = LoopbackServer::spawn_raw(|s, path, _| match path {
        "/range" => write_206(
            s,
            "ETag: \"same\"\r\nContent-Range: bytes 3-5/6\r\n",
            b"old",
        ),
        "/fresh" => write_http(s, "200 OK", "ETag: \"same\"\r\n", b"NEWNEW"),
        _ => write_http(s, "404 Not Found", "", b""),
    });
    let range_loc = format!("Location: {}\r\n", mirror.url("range"));
    let fresh_loc = format!("Location: {}\r\n", mirror.url("fresh"));
    let origin = LoopbackServer::spawn_raw(move |s, _, lower| {
        hops += 1;
        if lower.contains("range: bytes=3-") {
            write_http(s, "302 Found", &range_loc, b"");
        } else if hops == 1 {
            write_stall(s, "ETag: \"same\"\r\n", 6, b"abc");
        } else {
            write_http(s, "302 Found", &fresh_loc, b"");
        }
    });
    let res = transfer(&origin.url("asset"), policy);
    let _ = (origin.finish(), mirror.finish());
    match policy {
        ResumePolicy::Validated => assert_eq!(res.expect("restart"), (b"NEWNEW".to_vec(), 3)),
        ResumePolicy::Verified => {
            assert!(matches!(res, Err(TransferError::Changed { .. })), "{res:?}");
        }
        ResumePolicy::None => unreachable!(),
    }
}

#[kithara::test(native, flash(false))]
fn transfer_rejects_chunked_body_truncated_before_final_chunk() {
    let srv = LoopbackServer::spawn_raw(|s, _, _| {
        let _ =
            s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nabcdef\r\n");
        let _ = (s.flush(), s.shutdown(Shutdown::Both));
    });
    let err = transfer_timed(&srv.url("chunked"), 500, 3_000, ResumePolicy::None).expect_err("eof");
    let _ = srv.finish();
    assert!(matches!(err, TransferError::Request { .. }), "{err}");
}

#[kithara::test(native, flash(false), timeout(Long))]
fn transfer_retries_stalled_non_resumable_body_and_honors_overall_deadline() {
    let mut attempts = 0usize;
    let retry = LoopbackServer::spawn_raw(move |s, _, _| {
        attempts += 1;
        if attempts == 1 {
            write_stall(s, "", 6, b"abc");
        } else {
            write_http(s, "200 OK", "", b"ABCDEF");
        }
    });
    let res = transfer(&retry.url("retry"), ResumePolicy::None).expect("retry stalled");
    let _ = retry.finish();
    assert_eq!(res, (b"ABCDEF".to_vec(), 2));

    let trickle = LoopbackServer::spawn_raw(|s, _, _| {
        write_stall(s, "", 64, b"");
        for _ in 0..12 {
            kithara_platform::thread::sleep(Duration::from_millis(60));
            if s.write_all(b"abcd").is_err() || s.flush().is_err() {
                break;
            }
        }
    });
    let started = Instant::now();
    let err =
        transfer_timed(&trickle.url("trickle"), 5_000, 180, ResumePolicy::None).expect_err("slow");
    let elapsed = started.elapsed();
    let _ = trickle.finish();
    assert!(matches!(err, TransferError::Timeout { .. }), "{err}");
    assert!(
        elapsed < Duration::from_secs(3),
        "waited too long: {elapsed:?}"
    );
}

#[kithara::test(native, flash(false))]
fn transfer_enforces_deadline_before_returning_empty_ok() {
    let srv = LoopbackServer::spawn_raw(|s, _, _| {
        kithara_platform::thread::sleep(Duration::from_millis(120));
        write_http(s, "200 OK", "", b"");
    });
    let err = transfer_timed(&srv.url("empty"), 2_000, 60, ResumePolicy::None).expect_err("eof");
    let _ = srv.finish();
    assert!(matches!(err, TransferError::Timeout { .. }), "{err}");
}

#[kithara::test(native, flash(false))]
fn transfer_omits_referer_on_cross_host_redirect() {
    let target = LoopbackServer::vod(vec![("/final", b"ok".to_vec())]);
    let loc = format!("Location: {}\r\n", target.url("final"));
    let redir = LoopbackServer::spawn_raw(move |s, _, _| write_http(s, "302 Found", &loc, b""));
    let (bytes, _) = transfer(&redir.url("start?token=secret"), ResumePolicy::None).expect("redir");
    assert_eq!(bytes, b"ok");
    let _ = redir.finish();
    let reqs = target.finish();
    assert_eq!(reqs.len(), 1);
    assert!(!reqs[0].headers.contains("referer:"), "{}", reqs[0].headers);
}

#[kithara::test(native, flash(false))]
#[case::signed("ETag: \"v1\"\r\nContent-Range: bytes +3-+5/+6\r\n")]
#[case::duplicate("ETag: \"v1\"\r\nContent-Range: bytes 3-5/6\r\nContent-Range: bytes 3-5/6\r\n")]
fn transfer_rejects_signed_or_duplicate_content_range_headers(#[case] bad_headers: &'static str) {
    let srv = LoopbackServer::spawn_raw(move |s, _, lower| {
        if lower.contains("range: bytes=3-") {
            write_206(s, bad_headers, b"def");
        } else {
            write_stall(s, "ETag: \"v1\"\r\n", 6, b"abc");
        }
    });
    let err = transfer(&srv.url("cr"), ResumePolicy::Verified).expect_err("invalid Content-Range");
    let _ = srv.finish();
    assert!(matches!(err, TransferError::Resume { .. }), "{err}");
}

#[kithara::test(native, flash(false))]
fn decrypt_bundle_preserves_media_segment_named_dot_key() {
    let srv = LoopbackServer::vod_v1(
        &key_v1("enc.key", "", "seg.key"),
        vec![
            ("/enc.key", KEY1.to_vec()),
            ("/seg.key", aes_cbc(KEY1, IV1, b"payload-in-dot-key")),
        ],
    );
    let (dir, drm) = hydrate_ok("drm", &srv.url("master.m3u8"), &opts());
    drop(srv.finish());

    let plain = decrypt_bundle(&BuildContext::new(dir.path(), "plain"), &drm).expect("decrypt");
    let (drm_m, plain_m) = (manifest(&drm), manifest(&plain));
    assert_eq!((drm_m.resources.len(), plain_m.resources.len()), (4, 3));
    let media = plain_m
        .resources
        .iter()
        .find(|r| r.content_type != "application/vnd.apple.mpegurl")
        .expect("media .key");
    assert_eq!(
        std::fs::read(dir.path().join(&media.file)).expect("seg.key"),
        b"payload-in-dot-key"
    );
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CredentialHint {
    Named,
    Omitted,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Entrypoint {
    Hydrate,
    Flatten,
}

impl Entrypoint {
    fn run(self, id: &str, url: &Url, o: &Options) -> HydrateError {
        match self {
            Self::Hydrate => hydrate_err(id, url, o),
            Self::Flatten => flatten(url, o).expect_err("flatten error"),
        }
    }
}

#[kithara::test(native, flash(false))]
#[case::auth_401(Entrypoint::Hydrate, 401, "TEST_TOKEN", CredentialHint::Named)]
#[case::auth_401_flatten(Entrypoint::Flatten, 401, "TEST_TOKEN", CredentialHint::Named)]
#[case::server_500(Entrypoint::Hydrate, 500, "500", CredentialHint::Omitted)]
#[case::server_500_flatten(Entrypoint::Flatten, 500, "500", CredentialHint::Omitted)]
fn status_failures_redact_query_and_scope_credential_hints(
    #[case] entry: Entrypoint,
    #[case] status: u16,
    #[case] expected: &'static str,
    #[case] hint: CredentialHint,
) {
    let srv = LoopbackServer::serve(vec![("/master.m3u8", status, b"err".to_vec())]);
    let url = srv.url("master.m3u8?token=must-not-leak");
    let err = entry.run("bundle", &url, &opts());
    drop(srv.finish());
    match hint {
        CredentialHint::Named => assert!(
            matches!(
                err,
                HydrateError::AuthStatus {
                    status: StatusCode::UNAUTHORIZED,
                    ..
                }
            ),
            "{err}"
        ),
        CredentialHint::Omitted => assert!(
            matches!(
                err,
                HydrateError::Status {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    ..
                }
            ),
            "{err}"
        ),
    }
    let msg = err.to_string();
    assert!(
        !msg.contains("must-not-leak") && msg.contains(expected),
        "{msg}"
    );
    if hint == CredentialHint::Omitted {
        assert!(
            !msg.contains("TEST_TOKEN") && !msg.contains("refresh"),
            "{msg}"
        );
    }
}

#[kithara::test(native, flash(false))]
#[case::live(
    Entrypoint::Hydrate,
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\none.m4s\n",
    "not VOD"
)]
#[case::live_flatten(
    Entrypoint::Flatten,
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\none.m4s\n",
    "not VOD"
)]
#[case::sample_aes(
    Entrypoint::Hydrate,
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n",
    "SAMPLE-AES"
)]
#[case::sample_aes_flatten(
    Entrypoint::Flatten,
    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n",
    "SAMPLE-AES"
)]
fn rejects_live_and_sample_aes_playlists(
    #[case] entry: Entrypoint,
    #[case] playlist: &'static [u8],
    #[case] expected: &'static str,
) {
    let srv = LoopbackServer::vod_v1(playlist, vec![]);
    let msg = entry
        .run("bundle", &srv.url("master.m3u8"), &opts())
        .to_string();
    drop(srv.finish());
    assert!(msg.contains(expected), "{msg}");
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParseFailure {
    MasterUtf8,
    MasterInvalid,
    MediaUtf8,
    MediaInvalid,
}

fn parse_failure_server(kind: ParseFailure) -> LoopbackServer {
    let master: &'static [u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    match kind {
        ParseFailure::MasterUtf8 => {
            LoopbackServer::vod(vec![("/master.m3u8", b"\xff\xfe\xfa".to_vec())])
        }
        ParseFailure::MasterInvalid => {
            LoopbackServer::vod(vec![("/master.m3u8", b"not a master playlist".to_vec())])
        }
        ParseFailure::MediaUtf8 => LoopbackServer::vod(vec![
            ("/master.m3u8", master.to_vec()),
            ("/v1.m3u8", b"\xff\xfe\xfa".to_vec()),
        ]),
        ParseFailure::MediaInvalid => LoopbackServer::vod(vec![
            ("/master.m3u8", master.to_vec()),
            ("/v1.m3u8", b"not a media playlist".to_vec()),
        ]),
    }
}

fn assert_parse_failure(err: &HydrateError, kind: ParseFailure) {
    match kind {
        ParseFailure::MasterUtf8 | ParseFailure::MediaUtf8 => {
            assert!(matches!(err, HydrateError::Utf8 { .. }), "{kind:?}: {err}");
        }
        ParseFailure::MasterInvalid => {
            assert!(
                matches!(err, HydrateError::Master { .. }),
                "{kind:?}: {err}"
            );
        }
        ParseFailure::MediaInvalid => {
            assert!(
                matches!(err, HydrateError::MediaPlaylist { .. }),
                "{kind:?}: {err}"
            );
        }
    }
}

#[kithara::test(native, flash(false))]
#[case::master_utf8(ParseFailure::MasterUtf8)]
#[case::master_invalid(ParseFailure::MasterInvalid)]
#[case::media_utf8(ParseFailure::MediaUtf8)]
#[case::media_invalid(ParseFailure::MediaInvalid)]
fn hydrate_rejects_malformed_or_invalid_playlists(#[case] kind: ParseFailure) {
    let srv = parse_failure_server(kind);
    let url = srv.url("master.m3u8");
    let err = hydrate_err("parse", &url, &opts());
    let reqs = srv.finish();
    assert_parse_failure(&err, kind);
    let expected = match kind {
        ParseFailure::MasterUtf8 | ParseFailure::MasterInvalid => 1,
        ParseFailure::MediaUtf8 | ParseFailure::MediaInvalid => 2,
    };
    assert_eq!(reqs.len(), expected);
}

#[kithara::test(native, flash(false))]
#[case::master_utf8(ParseFailure::MasterUtf8)]
#[case::master_invalid(ParseFailure::MasterInvalid)]
#[case::media_utf8(ParseFailure::MediaUtf8)]
#[case::media_invalid(ParseFailure::MediaInvalid)]
fn flatten_rejects_malformed_or_invalid_playlists(#[case] kind: ParseFailure) {
    let srv = parse_failure_server(kind);
    let url = srv.url("master.m3u8");
    let err = flatten(&url, &opts()).expect_err("flatten parse error");
    let reqs = srv.finish();
    assert_parse_failure(&err, kind);
    let expected = match kind {
        ParseFailure::MasterUtf8 | ParseFailure::MasterInvalid => 1,
        ParseFailure::MediaUtf8 | ParseFailure::MediaInvalid => 2,
    };
    assert_eq!(reqs.len(), expected);
}
