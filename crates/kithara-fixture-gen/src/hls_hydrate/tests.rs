use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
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
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tempfile::TempDir;
use tiny_http::{Response, Server, StatusCode as TinyStatus};
use url::Url;

use super::{HydrateError, KeyPolicy, Options, decrypt_bundle, flatten, hydrate};
use crate::{
    context::BuildContext,
    hls_manifest::Manifest,
    remote_file::{RemoteFileError, fetch_verified},
    transfer::{Deadline, ResumePolicy, TransferError, TransferRequest, build_client, download},
};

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
    fn finish(mut self) -> Vec<RecordedRequest> {
        self.close().expect("server handle").expect("server thread")
    }

    fn close(&mut self) -> Option<thread::Result<Vec<RecordedRequest>>> {
        let handle = self.handle.take()?;
        self.stop.store(true, Ordering::Release);
        drop(TcpStream::connect(self.address));
        Some(handle.join())
    }

    fn spawn_raw<F>(mut handler: F) -> Self
    where
        F: FnMut(&mut TcpStream, &str, &str) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            // Keep served sockets open unless handler closes them, so
            // simulated stalls hold silent connections rather than EOF.
            let mut open = Vec::new();
            let mut recorded = Vec::new();
            while let Ok((mut stream, _)) = listener.accept() {
                if signal.load(Ordering::Acquire) {
                    break;
                }
                let Some(head) = request_head(&mut stream) else {
                    continue;
                };
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_owned();
                let lower = head.to_ascii_lowercase();
                recorded.push(RecordedRequest {
                    headers: lower.clone(),
                    path: path.clone(),
                });
                handler(&mut stream, &path, &lower);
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

struct StallingServer {
    handle: Option<JoinHandle<Vec<String>>>,
    stop: Arc<AtomicBool>,
    address: SocketAddr,
    url: Url,
}

impl StallingServer {
    fn new(first: &'static [u8], rest: &'static [u8], mode: ReplyMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let url = Url::parse(&format!("http://{address}/track")).expect("fixture URL");
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut asked_again = Vec::new();
            let mut open = Vec::new();
            let mut served = 0usize;
            while let Ok((mut stream, _)) = listener.accept() {
                if signal.load(Ordering::Acquire) {
                    break;
                }
                let Some(head) = request_head(&mut stream) else {
                    continue;
                };
                let lower = head.to_ascii_lowercase();
                let asks_again = match mode {
                    ReplyMode::AfterFirst => served > 0,
                    ReplyMode::OnRange(needle) => lower.contains(needle),
                };
                let reply = if asks_again { rest } else { first };
                served = served.saturating_add(1);
                if stream.write_all(reply).is_ok() && asks_again {
                    asked_again.push(lower);
                }
                open.push(stream);
            }
            asked_again
        });
        Self {
            handle: Some(handle),
            stop,
            address,
            url,
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.close().expect("server handle").expect("server thread")
    }

    fn close(&mut self) -> Option<thread::Result<Vec<String>>> {
        let handle = self.handle.take()?;
        self.stop.store(true, Ordering::Release);
        drop(TcpStream::connect(self.address));
        Some(handle.join())
    }
}

impl Drop for StallingServer {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn request_head(stream: &mut TcpStream) -> Option<String> {
    const HEAD_WAIT: Duration = Duration::from_secs(10);

    stream.set_read_timeout(Some(HEAD_WAIT)).ok()?;
    let mut head = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        head.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(head).ok()
}

struct TestServer {
    handle: JoinHandle<HashMap<String, usize>>,
    url: Url,
}

impl TestServer {
    fn new(routes: HashMap<&'static str, (u16, &'static [u8])>, requests: usize) -> Self {
        let server = Server::http("127.0.0.1:0").expect("bind test server");
        let url =
            Url::parse(&format!("http://{}/", server.server_addr())).expect("test server URL");
        let handle = thread::spawn(move || {
            let mut counts = HashMap::new();
            for _ in 0..requests {
                let Some(request) = server
                    .recv_timeout(Duration::from_secs(2))
                    .expect("receive request")
                else {
                    break;
                };
                let path = request
                    .url()
                    .split('?')
                    .next()
                    .unwrap_or_else(|| request.url());
                *counts.entry(path.to_owned()).or_insert(0) += 1;
                let (status, body) = routes.get(path).copied().unwrap_or((404, b"missing"));
                request
                    .respond(Response::from_data(body).with_status_code(TinyStatus(status)))
                    .expect("respond");
            }
            counts
        });
        Self { handle, url }
    }

    fn finish(self) -> HashMap<String, usize> {
        self.handle.join().expect("server thread")
    }
}

fn options() -> Options {
    Options {
        refresh: &["TEST_TOKEN"],
        stall: Duration::from_millis(200),
        timeout: Duration::from_secs(2),
        key: None,
    }
}

fn encrypt_aes128_cbc(key: [u8; 16], iv: [u8; 16], plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(plain.len() + 16);
    out.extend_from_slice(plain);
    out.resize(plain.len() + 16, 0);
    Encryptor::<Aes128>::new((&key).into(), (&iv).into())
        .encrypt_padded::<Pkcs7>(&mut out, plain.len())
        .expect("one padding block reserved")
        .to_vec()
}

fn write_http_response(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let mut reply = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    let _ = stream.write_all(&reply);
    let _ = stream.flush();
}

#[kithara::test(native, flash(false))]
fn flatten_decrypts_the_widest_variant_in_playlist_order() {
    const INIT: &[u8] = &[
        0x48, 0xab, 0x79, 0x2e, 0x23, 0x31, 0xa7, 0x05, 0x0d, 0xbc, 0x55, 0xca, 0x73, 0x67, 0x05,
        0x0b,
    ];
    const ONE: &[u8] = &[
        0x36, 0x20, 0xcd, 0x73, 0xdc, 0x2c, 0xac, 0xe0, 0xe8, 0x81, 0xb1, 0xf2, 0xe2, 0xd5, 0x7c,
        0x63,
    ];
    const TWO: &[u8] = &[
        0xec, 0x84, 0xc1, 0x8b, 0xdb, 0x4d, 0xd0, 0x41, 0xef, 0x43, 0x55, 0xaa, 0xe7, 0x79, 0xf1,
        0xc4,
    ];
    let server = TestServer::new(
        HashMap::from([
            (
                "/master.m3u8",
                (
                    200,
                    b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nhigh.m3u8\n"
                        .as_slice(),
                ),
            ),
            (
                "/high.m3u8",
                (
                    200,
                    b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n"
                        .as_slice(),
                ),
            ),
            ("/key.bin", (200, b"0123456789abcdef".as_slice())),
            ("/init.mp4", (200, INIT)),
            ("/one.m4s", (200, ONE)),
            ("/two.m4s", (200, TWO)),
        ]),
        6,
    );
    let bytes = flatten(
        &server.url.join("master.m3u8").expect("master URL"),
        &options(),
    )
    .expect("flatten VOD");
    let counts = server.finish();
    assert_eq!(bytes, b"initonetwo");
    assert!(!counts.contains_key("/low.m3u8"));
    assert_eq!(counts.get("/key.bin"), Some(&1));
}

#[kithara::test(native, flash(false))]
fn remote_file_rejects_truncation_corruption_and_missing_content() {
    let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let server = TestServer::new(
        HashMap::from([
            ("/valid", (200, b"abc".as_slice())),
            ("/short", (200, b"ab".as_slice())),
            ("/corrupt", (200, b"bad".as_slice())),
            ("/missing", (404, b"missing".as_slice())),
        ]),
        4,
    );
    let fetch = |path| {
        let url = server.url.join(path).expect("fixture URL");
        fetch_verified(
            &url,
            digest,
            3,
            Duration::from_secs(2),
            Duration::from_secs(2),
        )
    };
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
    assert_eq!(server.finish().values().sum::<usize>(), 4);
}

#[kithara::test(native, flash(false))]
fn remote_file_resumes_a_stalled_transfer_from_the_byte_it_reached() {
    let digest = "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721";
    let server = StallingServer::new(
        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc".as_slice(),
        b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\n\
          Content-Range: bytes 3-5/6\r\n\r\ndef"
            .as_slice(),
        ReplyMode::OnRange("range: bytes=3-"),
    );

    let bytes = fetch_verified(
        &server.url,
        digest,
        6,
        Duration::from_secs(10),
        Duration::from_millis(200),
    )
    .expect("resumed bytes");

    assert_eq!(bytes, b"abcdef");
    let asked_again = server.finish();
    assert!(!asked_again.is_empty(), "expected resumed range request");
    assert!(
        asked_again
            .iter()
            .all(|head| head.contains("range: bytes=3-")),
        "{asked_again:?}"
    );
}

#[kithara::test(native, flash(false))]
fn remote_file_asks_again_when_a_request_goes_unanswered() {
    let digest = "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721";
    let server = StallingServer::new(
        b"".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef".as_slice(),
        ReplyMode::AfterFirst,
    );

    let bytes = fetch_verified(
        &server.url,
        digest,
        6,
        Duration::from_secs(10),
        Duration::from_millis(200),
    )
    .expect("answered bytes");

    assert_eq!(bytes, b"abcdef");
    let asked_again = server.finish();
    assert!(
        asked_again
            .first()
            .is_some_and(|head| !head.contains("range:")),
        "{asked_again:?}"
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_sends_account_headers_only_to_keyserver_origin() {
    let keyserver = LoopbackServer::spawn_raw(|stream, path, _| {
        if path == "/key.bin" {
            write_http_response(stream, "200 OK", "", b"0123456789abcdef");
        } else {
            write_http_response(stream, "404 Not Found", "", b"");
        }
    });
    let keyserver_url = Url::parse(&format!("http://{}/", keyserver.address)).expect("key URL");
    let playlist: &'static [u8] = Box::leak(
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"{keyserver_url}key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n"
        )
        .into_bytes()
        .into_boxed_slice(),
    );
    let cdn = LoopbackServer::spawn_raw(move |stream, path, _| match path {
        "/master.m3u8" => write_http_response(
            stream,
            "200 OK",
            "",
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n",
        ),
        "/v1.m3u8" => write_http_response(stream, "200 OK", "", playlist),
        "/init.mp4" => write_http_response(stream, "200 OK", "", b"init-bytes"),
        "/seg.m4s" => write_http_response(stream, "200 OK", "", b"seg-bytes"),
        _ => write_http_response(stream, "404 Not Found", "", b""),
    });

    let mut key_headers = HeaderMap::new();
    key_headers.insert(
        HeaderName::from_static("x-auth-token"),
        HeaderValue::from_static("secret-auth"),
    );
    key_headers.insert(
        HeaderName::from_static("x-sp-zv"),
        HeaderValue::from_static("secret-sp"),
    );
    key_headers.insert(
        HeaderName::from_static("x-encrypted-key"),
        HeaderValue::from_static("aaaaaaaa"),
    );
    let opts = Options {
        refresh: &["TEST_TOKEN"],
        stall: Duration::from_secs(2),
        timeout: Duration::from_secs(5),
        key: Some(KeyPolicy {
            allowed_origin: keyserver_url,
            headers: key_headers,
            processor: Box::new(Ok),
        }),
    };
    let master_url = Url::parse(&format!("http://{}/master.m3u8", cdn.address)).expect("master");
    let temp = TempDir::new().expect("temp store");
    hydrate(
        &BuildContext::new(temp.path(), "scoped"),
        &master_url,
        &opts,
    )
    .expect("hydrate with keyserver-scoped headers");

    let cdn_reqs = cdn.finish();
    let key_reqs = keyserver.finish();
    assert_eq!(cdn_reqs.len(), 4);
    for req in &cdn_reqs {
        assert!(
            !req.headers.contains("x-auth-token"),
            "CDN request {} leaked x-auth-token",
            req.path
        );
        assert!(
            !req.headers.contains("x-sp-zv"),
            "CDN request {} leaked x-sp-zv",
            req.path
        );
        assert!(
            !req.headers.contains("x-encrypted-key"),
            "CDN request {} leaked x-encrypted-key",
            req.path
        );
    }
    assert_eq!(key_reqs.len(), 1);
    assert!(key_reqs[0].headers.contains("x-auth-token: secret-auth"));
    assert!(key_reqs[0].headers.contains("x-sp-zv: secret-sp"));
    assert!(key_reqs[0].headers.contains("x-encrypted-key: aaaaaaaa"));
}

#[kithara::test(native, flash(false))]
fn hydrate_rejects_keyserver_redirect_without_following() {
    let sink = LoopbackServer::spawn_raw(|stream, _, _| {
        write_http_response(stream, "200 OK", "", b"0123456789abcdef");
    });
    let sink_url = Url::parse(&format!("http://{}/stolen-key", sink.address)).expect("sink URL");
    let location_hdr: &'static str =
        Box::leak(format!("Location: {sink_url}\r\n").into_boxed_str());
    let keyserver = LoopbackServer::spawn_raw(move |stream, _, _| {
        write_http_response(stream, "302 Found", location_hdr, b"");
    });
    let keyserver_url =
        Url::parse(&format!("http://{}/key.bin", keyserver.address)).expect("key URL");
    let v1: &'static [u8] = Box::leak(
        format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"{keyserver_url}\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n"
        )
        .into_bytes()
        .into_boxed_slice(),
    );
    let cdn = LoopbackServer::spawn_raw(move |stream, path, _| match path {
        "/master.m3u8" => write_http_response(
            stream,
            "200 OK",
            "",
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n",
        ),
        "/v1.m3u8" => write_http_response(stream, "200 OK", "", v1),
        _ => write_http_response(stream, "404 Not Found", "", b""),
    });

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-auth-token"),
        HeaderValue::from_static("secret"),
    );
    let opts = Options {
        refresh: &["TEST_TOKEN"],
        stall: Duration::from_secs(2),
        timeout: Duration::from_secs(5),
        key: Some(KeyPolicy {
            allowed_origin: keyserver_url,
            headers,
            processor: Box::new(Ok),
        }),
    };
    let master_url = Url::parse(&format!("http://{}/master.m3u8", cdn.address)).expect("master");
    let temp = TempDir::new().expect("temp store");
    let error = hydrate(&BuildContext::new(temp.path(), "redir"), &master_url, &opts)
        .expect_err("keyserver redirect must be refused");

    let sink_reqs = sink.finish();
    let _ = keyserver.finish();
    let _ = cdn.finish();
    assert!(
        matches!(
            error,
            HydrateError::KeyRedirect {
                status: reqwest::StatusCode::FOUND,
                ..
            }
        ),
        "unexpected error: {error}"
    );
    assert!(
        sink_reqs.is_empty(),
        "redirect target must never be contacted"
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_rejects_key_url_with_wrong_origin_or_http_downgrade() {
    let allowed = Url::parse("https://zvuk.com").expect("origin URL");
    for key_uri in [
        "http://zvuk.com/keyserver/api/v1/key",
        "https://attacker.invalid/keyserver/api/v1/key",
        "https://user:pass@zvuk.com/keyserver/api/v1/key",
        "https://user@zvuk.com/keyserver/api/v1/key",
        "blob:https://zvuk.com/keyserver/api/v1/key",
        "https://zvuk.com:8443/keyserver/api/v1/key",
    ] {
        let v1: &'static [u8] = Box::leak(
            format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"{key_uri}\",IV=0x00000000000000000000000000000001\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n"
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let server = TestServer::new(
            HashMap::from([
                (
                    "/master.m3u8",
                    (
                        200,
                        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n".as_slice(),
                    ),
                ),
                ("/v1.m3u8", (200, v1)),
            ]),
            2,
        );
        let opts = Options {
            refresh: &["TEST_TOKEN"],
            stall: Duration::from_secs(2),
            timeout: Duration::from_secs(5),
            key: Some(KeyPolicy {
                allowed_origin: allowed.clone(),
                headers: HeaderMap::new(),
                processor: Box::new(Ok),
            }),
        };
        let temp = TempDir::new().expect("temp store");
        let error = hydrate(
            &BuildContext::new(temp.path(), "origin"),
            &server.url.join("master.m3u8").expect("master"),
            &opts,
        )
        .expect_err("wrong key origin must fail");
        let _ = server.finish();
        assert!(
            matches!(error, HydrateError::KeyOrigin { .. }),
            "unexpected error for {key_uri}: {error}"
        );
    }
}

#[kithara::test(native, flash(false))]
fn transfer_assembles_multiple_partial_206_ranges_and_rejects_incomplete_tail() {
    let server = LoopbackServer::spawn_raw(|stream, _, lower| {
        if lower.contains("range: bytes=5-") {
            write_http_response(
                stream,
                "206 Partial Content",
                "Content-Range: bytes 5-5/6\r\n",
                b"f",
            );
        } else if lower.contains("range: bytes=3-") {
            write_http_response(
                stream,
                "206 Partial Content",
                "Content-Range: bytes 3-4/6\r\n",
                b"de",
            );
        } else {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc");
            let _ = stream.flush();
        }
    });
    let url = Url::parse(&format!("http://{}/part", server.address)).expect("URL");
    let client = build_client(&url, Duration::from_millis(200), true).expect("client");
    let (bytes, count) = download(&TransferRequest {
        client: &client,
        deadline: Deadline::new(Duration::from_secs(5)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::Verified,
        url: &url,
    })
    .expect("multi-part 206 resume");
    let _ = server.finish();
    assert_eq!(bytes, b"abcdef");
    assert!(count >= 3);

    let broken = LoopbackServer::spawn_raw(|stream, _, lower| {
        if lower.contains("range: bytes=5-") {
            write_http_response(stream, "416 Range Not Satisfiable", "", b"");
        } else if lower.contains("range: bytes=3-") {
            write_http_response(
                stream,
                "206 Partial Content",
                "Content-Range: bytes 3-4/6\r\n",
                b"de",
            );
        } else {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc");
            let _ = stream.flush();
        }
    });
    let url = Url::parse(&format!("http://{}/broken", broken.address)).expect("URL");
    let client = build_client(&url, Duration::from_millis(200), true).expect("client");
    let error = download(&TransferRequest {
        client: &client,
        deadline: Deadline::new(Duration::from_secs(5)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::Verified,
        url: &url,
    })
    .expect_err("truncated 5-of-6 body must never succeed");
    let _ = broken.finish();
    assert!(matches!(error, TransferError::Status { .. }), "{error}");
}

#[kithara::test(native, flash(false))]
fn transfer_rejects_changed_etag_or_total_across_resume() {
    let etag_server = LoopbackServer::spawn_raw(|stream, _, lower| {
        if lower.contains("range: bytes=3-") {
            assert!(
                lower.contains("if-range: \"v1\""),
                "missing If-Range header: {lower}"
            );
            write_http_response(
                stream,
                "206 Partial Content",
                "ETag: \"v2\"\r\nContent-Range: bytes 3-5/6\r\n",
                b"def",
            );
        } else {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 6\r\n\r\nabc");
            let _ = stream.flush();
        }
    });
    let url = Url::parse(&format!("http://{}/etag", etag_server.address)).expect("URL");
    let client = build_client(&url, Duration::from_millis(200), true).expect("client");
    let err = download(&TransferRequest {
        client: &client,
        deadline: Deadline::new(Duration::from_secs(5)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::Verified,
        url: &url,
    })
    .expect_err("changed ETag must fail");
    let _ = etag_server.finish();
    assert!(matches!(err, TransferError::Changed { .. }), "{err}");

    let total_server = LoopbackServer::spawn_raw(|stream, _, lower| {
        if lower.contains("range: bytes=3-") {
            write_http_response(
                stream,
                "206 Partial Content",
                "Content-Range: bytes 3-5/8\r\n",
                b"def",
            );
        } else {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc");
            let _ = stream.flush();
        }
    });
    let url = Url::parse(&format!("http://{}/total", total_server.address)).expect("URL");
    let client = build_client(&url, Duration::from_millis(200), true).expect("client");
    let err = download(&TransferRequest {
        client: &client,
        deadline: Deadline::new(Duration::from_secs(5)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::Verified,
        url: &url,
    })
    .expect_err("changed Content-Range total must fail");
    let _ = total_server.finish();
    assert!(matches!(err, TransferError::Changed { .. }), "{err}");
}

#[kithara::test(native, flash(false))]
fn transfer_completes_slow_progressing_non_resumable_body_longer_than_stall() {
    let server = LoopbackServer::spawn_raw(|stream, _, _| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\n");
        let _ = stream.flush();
        for chunk in [b"aaaa", b"bbbb", b"cccc", b"dddd"] {
            kithara_platform::thread::sleep(Duration::from_millis(70));
            let _ = stream.write_all(chunk);
            let _ = stream.flush();
        }
    });
    let url = Url::parse(&format!("http://{}/slow", server.address)).expect("URL");
    let client = build_client(&url, Duration::from_millis(120), true).expect("client");
    let (bytes, requests) = download(&TransferRequest {
        client: &client,
        deadline: Deadline::new(Duration::from_secs(3)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::None,
        url: &url,
    })
    .expect("slow progressing non-resumable transfer must finish within overall deadline");
    let _ = server.finish();
    assert_eq!(bytes, b"aaaabbbbccccdddd");
    assert_eq!(requests, 1);
}

#[kithara::test(native, flash(false))]
fn decrypt_bundle_and_flatten_use_map_key_and_iv_when_segment_key_changes() {
    const MAP_KEY: [u8; 16] = *b"0123456789abcdef";
    const SEG_KEY: [u8; 16] = *b"fedcba9876543210";
    const MAP_IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    const SEG_IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key_map.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key_seg.bin\",IV=0x00000000000000000000000000000002\n\
        #EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";

    let init_enc: &'static [u8] =
        Box::leak(encrypt_aes128_cbc(MAP_KEY, MAP_IV, b"init").into_boxed_slice());
    let seg_enc: &'static [u8] =
        Box::leak(encrypt_aes128_cbc(SEG_KEY, SEG_IV, b"one").into_boxed_slice());

    let server = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/key_map.bin", (200, MAP_KEY.as_slice())),
            ("/key_seg.bin", (200, SEG_KEY.as_slice())),
            ("/init.mp4", (200, init_enc)),
            ("/one.m4s", (200, seg_enc)),
        ]),
        12,
    );
    let master_url = server.url.join("master.m3u8").expect("master URL");
    let flat = flatten(&master_url, &options()).expect("flatten with distinct map key");
    assert_eq!(flat, b"initone");

    let store_dir = TempDir::new().expect("temp store");
    let drm_bytes = hydrate(
        &BuildContext::new(store_dir.path(), "drm"),
        &master_url,
        &options(),
    )
    .expect("hydrate drm");
    drop(server.finish());

    let plain_bytes = decrypt_bundle(&BuildContext::new(store_dir.path(), "plain"), &drm_bytes)
        .expect("decrypt drm bundle using map key and IV");
    let plain: Manifest =
        toml::from_str(std::str::from_utf8(&plain_bytes).expect("utf8")).expect("toml");
    let stored_mp4: Vec<Vec<u8>> = plain
        .resources
        .iter()
        .filter(|resource| resource.content_type == "audio/mp4")
        .map(|resource| std::fs::read(store_dir.path().join(&resource.file)).expect("read"))
        .collect();
    assert!(stored_mp4.contains(&b"init".to_vec()));
    assert!(stored_mp4.contains(&b"one".to_vec()));
}

#[kithara::test(native, flash(false))]
fn decrypt_bundle_and_flatten_reject_encrypted_map_without_explicit_iv() {
    const KEY: [u8; 16] = *b"0123456789abcdef";
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";

    let server = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/key.bin", (200, KEY.as_slice())),
            ("/init.mp4", (200, b"init".as_slice())),
            ("/one.m4s", (200, b"one".as_slice())),
        ]),
        7,
    );
    let master_url = server.url.join("master.m3u8").expect("master URL");
    let drm_dir = TempDir::new().expect("drm temp");
    let drm_bytes = hydrate(
        &BuildContext::new(drm_dir.path(), "drm"),
        &master_url,
        &options(),
    )
    .expect("DRM hydrate tolerates missing map IV");
    let flat_err = flatten(&master_url, &options())
        .expect_err("flatten must require explicit IV on encrypted EXT-X-MAP");
    drop(server.finish());
    assert!(
        matches!(flat_err, HydrateError::MissingMapIv { .. }),
        "{flat_err}"
    );

    let plain_dir = TempDir::new().expect("plain temp");
    let decrypt_err = decrypt_bundle(&BuildContext::new(plain_dir.path(), "plain"), &drm_bytes)
        .expect_err("decrypt_bundle must require explicit IV on encrypted EXT-X-MAP");
    assert!(
        matches!(decrypt_err, HydrateError::MissingMapIv { .. }),
        "{decrypt_err}"
    );
    assert_eq!(std::fs::read_dir(plain_dir.path()).expect("dir").count(), 0);
}

#[kithara::test(native, flash(false))]
fn hydrate_drm_preserves_multi_byterange_segments_sharing_uri_and_decrypt_bundle_rejects_plain() {
    const KEY: [u8; 16] = *b"0123456789abcdef";
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
        #EXT-X-BYTERANGE:4@0\n#EXTINF:4,\nshared.m4s\n\
        #EXT-X-BYTERANGE:4@4\n#EXTINF:4,\nshared.m4s\n\
        #EXT-X-ENDLIST\n";

    let server = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/key.bin", (200, KEY.as_slice())),
            ("/shared.m4s", (200, b"abcdefgh".as_slice())),
        ]),
        4,
    );
    let master_url = server.url.join("master.m3u8").expect("master URL");
    let drm_dir = TempDir::new().expect("drm temp");
    let drm_bytes = hydrate(
        &BuildContext::new(drm_dir.path(), "drm"),
        &master_url,
        &options(),
    )
    .expect("multi-byterange DRM playlist must hydrate");
    drop(server.finish());

    let drm: Manifest =
        toml::from_str(std::str::from_utf8(&drm_bytes).expect("utf8")).expect("toml");
    let variant_text = drm
        .resources
        .iter()
        .filter(|resource| {
            resource.content_type == "application/vnd.apple.mpegurl" && resource.route != drm.master
        })
        .map(|resource| std::fs::read_to_string(drm_dir.path().join(&resource.file)).expect("read"))
        .collect::<Vec<_>>();
    assert_eq!(variant_text.len(), 1);
    assert!(variant_text[0].contains("#EXT-X-BYTERANGE:4@0"));
    assert!(variant_text[0].contains("#EXT-X-BYTERANGE:4@4"));

    let plain_dir = TempDir::new().expect("plain temp");
    let err = decrypt_bundle(&BuildContext::new(plain_dir.path(), "plain"), &drm_bytes)
        .expect_err("plain bundle must refuse byte-range playlists before writing");
    assert!(
        matches!(err, HydrateError::UnsupportedPlainByteRange { .. }),
        "{err}"
    );
    assert_eq!(std::fs::read_dir(plain_dir.path()).expect("dir").count(), 0);
}

#[kithara::test(native, flash(false))]
fn downloads_rewrites_and_deduplicates_a_complete_vod() {
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nv2.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-BYTERANGE:4@0\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n";
    const V2: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";
    let server = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/v2.m3u8", (200, V2)),
            ("/init.mp4", (200, b"init".as_slice())),
            ("/key.bin", (200, b"0123456789abcdef".as_slice())),
            ("/one.m4s", (200, b"one-full-resource".as_slice())),
            ("/two.m4s", (200, b"two".as_slice())),
        ]),
        7,
    );
    let master_url = server.url.join("master.m3u8").expect("master URL");
    let temp = TempDir::new().expect("temporary store");
    let context = BuildContext::new(temp.path(), "bundle");

    let bytes = hydrate(&context, &master_url, &options()).expect("hydrate VOD");
    let manifest: Manifest = toml::from_str(std::str::from_utf8(&bytes).expect("manifest UTF-8"))
        .expect("manifest TOML");
    let counts = server.finish();

    assert_eq!(manifest.resources.len(), 7);
    assert_eq!(counts.get("/init.mp4"), Some(&1));
    assert_eq!(counts.get("/key.bin"), Some(&1));
    let playlists: Vec<_> = manifest
        .resources
        .iter()
        .filter(|resource| resource.content_type == "application/vnd.apple.mpegurl")
        .map(|resource| {
            std::fs::read_to_string(temp.path().join(&resource.file)).expect("rewritten playlist")
        })
        .collect();
    assert!(
        playlists
            .iter()
            .all(|playlist| !playlist.contains("127.0.0.1"))
    );
    assert!(
        playlists
            .iter()
            .any(|playlist| playlist.contains("#EXT-X-BYTERANGE:4@0"))
    );
    assert!(
        playlists
            .iter()
            .all(|playlist| !playlist.contains("key.bin"))
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_then_decrypt_bundle_derives_plain_without_second_download() {
    const KEY: [u8; 16] = *b"0123456789abcdef";
    const EXPLICIT_IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x00000000000000000000000000000001\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";

    let init_enc: &'static [u8] =
        Box::leak(encrypt_aes128_cbc(KEY, EXPLICIT_IV, b"init").into_boxed_slice());
    let one_enc: &'static [u8] =
        Box::leak(encrypt_aes128_cbc(KEY, EXPLICIT_IV, b"one").into_boxed_slice());
    let two_enc: &'static [u8] =
        Box::leak(encrypt_aes128_cbc(KEY, 8_u128.to_be_bytes(), b"two").into_boxed_slice());

    let server = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/key.bin", (200, KEY.as_slice())),
            ("/init.mp4", (200, init_enc)),
            ("/one.m4s", (200, one_enc)),
            ("/two.m4s", (200, two_enc)),
        ]),
        6,
    );
    let master_url = server.url.join("master.m3u8").expect("master URL");
    let store_dir = TempDir::new().expect("shared temp store");

    let drm_bytes = hydrate(
        &BuildContext::new(store_dir.path(), "drm"),
        &master_url,
        &options(),
    )
    .expect("hydrate drm");
    drop(server.finish());

    let plain_bytes = decrypt_bundle(&BuildContext::new(store_dir.path(), "plain"), &drm_bytes)
        .expect("derive plain from DRM snapshot offline");

    let drm: Manifest =
        toml::from_str(std::str::from_utf8(&drm_bytes).expect("drm utf8")).expect("drm toml");
    let plain: Manifest =
        toml::from_str(std::str::from_utf8(&plain_bytes).expect("plain utf8")).expect("plain toml");

    assert!(
        drm.resources
            .iter()
            .any(|resource| resource.file.ends_with(".key")),
        "DRM manifest must keep key file"
    );
    assert!(
        plain
            .resources
            .iter()
            .all(|resource| !resource.route.ends_with(".key") && !resource.file.ends_with(".key")),
        "plain manifest must store no key files"
    );
    assert_eq!(plain.resources.len(), 5);

    for resource in plain
        .resources
        .iter()
        .filter(|resource| resource.content_type == "application/vnd.apple.mpegurl")
    {
        let text =
            std::fs::read_to_string(store_dir.path().join(&resource.file)).expect("playlist");
        assert!(!text.contains("#EXT-X-KEY"), "{text}");
        assert!(!text.contains("#EXT-X-SESSION-KEY"), "{text}");
        assert!(!text.contains("key.bin"), "{text}");
    }

    let plain_mp4: Vec<_> = plain
        .resources
        .iter()
        .filter(|resource| resource.content_type == "audio/mp4")
        .map(|resource| std::fs::read(store_dir.path().join(&resource.file)).expect("plain mp4"))
        .collect();
    let drm_mp4: Vec<_> = drm
        .resources
        .iter()
        .filter(|resource| resource.content_type == "audio/mp4")
        .map(|resource| std::fs::read(store_dir.path().join(&resource.file)).expect("drm mp4"))
        .collect();
    assert_eq!(plain_mp4.len(), 3);
    assert_eq!(drm_mp4.len(), 3);
    for (plain_item, drm_item) in plain_mp4.iter().zip(drm_mp4.iter()) {
        assert_ne!(plain_item, drm_item);
    }
    assert!(plain_mp4.contains(&b"init".to_vec()));
    assert!(plain_mp4.contains(&b"one".to_vec()));
    assert!(plain_mp4.contains(&b"two".to_vec()));
}

#[kithara::test(native, flash(false))]
fn rehydrating_changed_bytes_into_same_store_writes_new_child_entries() {
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n";

    let s1 = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/seg.m4s", (200, b"first-edition".as_slice())),
        ]),
        3,
    );
    let s2 = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/seg.m4s", (200, b"second-edition".as_slice())),
        ]),
        3,
    );

    let store_dir = TempDir::new().expect("shared store");
    let first_bytes = hydrate(
        &BuildContext::new(store_dir.path(), "same_asset"),
        &s1.url.join("master.m3u8").expect("m1"),
        &options(),
    )
    .expect("first hydrate");
    let _ = s1.finish();
    let second_bytes = hydrate(
        &BuildContext::new(store_dir.path(), "same_asset"),
        &s2.url.join("master.m3u8").expect("m2"),
        &options(),
    )
    .expect("second hydrate");
    let _ = s2.finish();

    let m1: Manifest =
        toml::from_str(std::str::from_utf8(&first_bytes).expect("utf8")).expect("m1");
    let m2: Manifest =
        toml::from_str(std::str::from_utf8(&second_bytes).expect("utf8")).expect("m2");
    let f1 = m1
        .resources
        .iter()
        .find(|resource| resource.content_type == "audio/mp4")
        .expect("seg1");
    let f2 = m2
        .resources
        .iter()
        .find(|resource| resource.content_type == "audio/mp4")
        .expect("seg2");
    assert_ne!(f1.file, f2.file);
    assert_eq!(
        std::fs::read(store_dir.path().join(&f2.file)).expect("read v2"),
        b"second-edition"
    );
}

#[kithara::test(native, flash(false))]
fn hydrate_resumes_stalled_media_segment_from_byte_offset() {
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n";

    let server = LoopbackServer::spawn_raw(|stream, path, lower| match path {
        "/master.m3u8" => write_http_response(stream, "200 OK", "", MASTER),
        "/v1.m3u8" => write_http_response(stream, "200 OK", "", V1),
        "/seg.m4s" if lower.contains("range: bytes=3-") => {
            assert!(
                lower.contains("if-range: \"seg-v1\""),
                "missing If-Range on HLS resume: {lower}"
            );
            write_http_response(
                stream,
                "206 Partial Content",
                "ETag: \"seg-v1\"\r\nContent-Range: bytes 3-5/6\r\n",
                b"def",
            );
        }
        "/seg.m4s" => {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nETag: \"seg-v1\"\r\nContent-Length: 6\r\n\r\nabc");
            let _ = stream.flush();
        }
        _ => write_http_response(stream, "404 Not Found", "", b""),
    });

    let master_url =
        Url::parse(&format!("http://{}/master.m3u8", server.address)).expect("master URL");
    let temp = TempDir::new().expect("temporary store");
    let context = BuildContext::new(temp.path(), "resume");
    let manifest_bytes = hydrate(&context, &master_url, &options()).expect("resumed hydrate");
    let reqs = server.finish();

    let manifest: Manifest =
        toml::from_str(std::str::from_utf8(&manifest_bytes).expect("utf8")).expect("toml");
    assert_eq!(manifest.resources.len(), 3);
    let seg = manifest
        .resources
        .iter()
        .find(|resource| resource.content_type == "audio/mp4")
        .expect("segment resource");
    let bytes = std::fs::read(temp.path().join(&seg.file)).expect("read stored segment");
    assert_eq!(bytes, b"abcdef");
    assert!(reqs.iter().any(|req| req.path == "/seg.m4s"
        && req.headers.contains("range: bytes=3-")
        && req.headers.contains("if-range: \"seg-v1\"")));
}

#[kithara::test(native, flash(false))]
fn hydrate_restarts_stalled_media_segment_without_validator_instead_of_splicing() {
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg.m4s\n#EXT-X-ENDLIST\n";

    let mut seg_attempts = 0usize;
    let server = LoopbackServer::spawn_raw(move |stream, path, lower| match path {
        "/master.m3u8" => write_http_response(stream, "200 OK", "", MASTER),
        "/v1.m3u8" => write_http_response(stream, "200 OK", "", V1),
        "/seg.m4s" => {
            assert!(
                !lower.contains("range:"),
                "unvalidated media must restart without Range: {lower}"
            );
            seg_attempts += 1;
            if seg_attempts == 1 {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc");
                let _ = stream.flush();
            } else {
                write_http_response(stream, "200 OK", "", b"ABCDEF");
            }
        }
        _ => write_http_response(stream, "404 Not Found", "", b""),
    });

    let master_url =
        Url::parse(&format!("http://{}/master.m3u8", server.address)).expect("master URL");
    let temp = TempDir::new().expect("temporary store");
    let manifest_bytes = hydrate(
        &BuildContext::new(temp.path(), "noval"),
        &master_url,
        &options(),
    )
    .expect("restarted hydrate without validator");
    let reqs = server.finish();

    let seg_reqs: Vec<_> = reqs.iter().filter(|req| req.path == "/seg.m4s").collect();
    assert_eq!(seg_reqs.len(), 2);
    assert!(seg_reqs.iter().all(|req| !req.headers.contains("range:")));

    let manifest: Manifest =
        toml::from_str(std::str::from_utf8(&manifest_bytes).expect("utf8")).expect("toml");
    let seg = manifest
        .resources
        .iter()
        .find(|resource| resource.content_type == "audio/mp4")
        .expect("segment resource");
    let bytes = std::fs::read(temp.path().join(&seg.file)).expect("read restarted segment");
    assert_eq!(bytes, b"ABCDEF");
}

#[kithara::test(native, flash(false))]
fn transfer_rejects_chunked_body_truncated_before_final_chunk() {
    let server = LoopbackServer::spawn_raw(|stream, _, _| {
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nabcdef\r\n");
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });
    let url = Url::parse(&format!("http://{}/chunked", server.address)).expect("URL");
    let client = build_client(&url, Duration::from_millis(500), true).expect("client");
    let error = download(&TransferRequest {
        client: &client,
        deadline: Deadline::new(Duration::from_secs(3)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::None,
        url: &url,
    })
    .expect_err("truncated chunked body without 0-chunk terminator must fail");
    let _ = server.finish();
    assert!(matches!(error, TransferError::Request { .. }), "{error}");
}

#[kithara::test(native, flash(false))]
fn transfer_retries_stalled_non_resumable_body_and_honors_overall_deadline() {
    let mut attempts = 0usize;
    let retry_server = LoopbackServer::spawn_raw(move |stream, _, _| {
        attempts += 1;
        if attempts == 1 {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc");
            let _ = stream.flush();
        } else {
            write_http_response(stream, "200 OK", "", b"ABCDEF");
        }
    });
    let retry_url = Url::parse(&format!("http://{}/retry", retry_server.address)).expect("URL");
    let retry_client =
        build_client(&retry_url, Duration::from_millis(120), true).expect("retry client");
    let (bytes, requests) = download(&TransferRequest {
        client: &retry_client,
        deadline: Deadline::new(Duration::from_secs(3)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::None,
        url: &retry_url,
    })
    .expect("stalled non-resumable body must be retried cleanly");
    let _ = retry_server.finish();
    assert_eq!(bytes, b"ABCDEF");
    assert_eq!(requests, 2);

    let trickle_server = LoopbackServer::spawn_raw(|stream, _, _| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\n");
        let _ = stream.flush();
        for _ in 0..12 {
            kithara_platform::thread::sleep(Duration::from_millis(60));
            if stream.write_all(b"abcd").is_err() {
                break;
            }
            let _ = stream.flush();
        }
    });
    let trickle_url =
        Url::parse(&format!("http://{}/trickle", trickle_server.address)).expect("URL");
    let trickle_client =
        build_client(&trickle_url, Duration::from_secs(5), true).expect("trickle client");
    let started = kithara_platform::time::Instant::now();
    let error = download(&TransferRequest {
        client: &trickle_client,
        deadline: Deadline::new(Duration::from_millis(180)),
        headers: &HeaderMap::new(),
        observer: None,
        refresh: &[],
        resume: ResumePolicy::None,
        url: &trickle_url,
    })
    .expect_err("slow trickling stream must fail at overall deadline");
    let elapsed = started.elapsed();
    let _ = trickle_server.finish();
    assert!(matches!(error, TransferError::Timeout { .. }), "{error}");
    assert!(
        elapsed < Duration::from_secs(3),
        "overall deadline waited for per-read stall timeout: {elapsed:?}"
    );
}

#[kithara::test(native, flash(false))]
fn transfer_rejects_signed_or_duplicate_content_range_headers() {
    for bad_headers in [
        "ETag: \"v1\"\r\nContent-Range: bytes +3-+5/+6\r\n",
        "ETag: \"v1\"\r\nContent-Range: bytes 3-5/6\r\nContent-Range: bytes 3-5/6\r\n",
    ] {
        let server = LoopbackServer::spawn_raw(move |stream, _, lower| {
            if lower.contains("range: bytes=3-") {
                write_http_response(stream, "206 Partial Content", bad_headers, b"def");
            } else {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 6\r\n\r\nabc");
                let _ = stream.flush();
            }
        });
        let url = Url::parse(&format!("http://{}/cr", server.address)).expect("URL");
        let client = build_client(&url, Duration::from_millis(200), true).expect("client");
        let error = download(&TransferRequest {
            client: &client,
            deadline: Deadline::new(Duration::from_secs(3)),
            headers: &HeaderMap::new(),
            observer: None,
            refresh: &[],
            resume: ResumePolicy::Verified,
            url: &url,
        })
        .expect_err("invalid Content-Range must be rejected");
        let _ = server.finish();
        assert!(matches!(error, TransferError::Resume { .. }), "{error}");
    }
}

#[kithara::test(native, flash(false))]
fn decrypt_bundle_and_flatten_reject_repeated_map_missing_iv_or_conflicting_key() {
    const K1: [u8; 16] = *b"0123456789abcdef";
    const K2: [u8; 16] = *b"fedcba9876543210";
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const MISSING_IV_SECOND_MAP: &[u8] =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"k1.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXTINF:4,\none.m4s\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"k2.bin\"\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";
    const CONFLICTING_SECOND_MAP: &[u8] =
        b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"k1.bin\",IV=0x00000000000000000000000000000001\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXTINF:4,\none.m4s\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"k2.bin\",IV=0x00000000000000000000000000000002\n\
        #EXT-X-MAP:URI=\"init.mp4\"\n\
        #EXTINF:4,\ntwo.m4s\n#EXT-X-ENDLIST\n";

    let server_missing = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, MISSING_IV_SECOND_MAP)),
            ("/k1.bin", (200, K1.as_slice())),
            ("/k2.bin", (200, K2.as_slice())),
            ("/init.mp4", (200, b"init".as_slice())),
            ("/one.m4s", (200, b"one".as_slice())),
            ("/two.m4s", (200, b"two".as_slice())),
        ]),
        9,
    );
    let url_missing = server_missing.url.join("master.m3u8").expect("master");
    let drm_dir = TempDir::new().expect("drm temp");
    let drm_missing = hydrate(
        &BuildContext::new(drm_dir.path(), "drm"),
        &url_missing,
        &options(),
    )
    .expect("hydrate repeated map");
    let flat_missing = flatten(&url_missing, &options())
        .expect_err("flatten must fail on second EXT-X-MAP missing explicit IV");
    drop(server_missing.finish());
    assert!(matches!(flat_missing, HydrateError::MissingMapIv { .. }));

    let plain_missing = TempDir::new().expect("plain missing temp");
    let decrypt_missing = decrypt_bundle(
        &BuildContext::new(plain_missing.path(), "plain"),
        &drm_missing,
    )
    .expect_err("decrypt_bundle must check repeated EXT-X-MAP explicit IV");
    assert!(matches!(decrypt_missing, HydrateError::MissingMapIv { .. }));
    assert_eq!(
        std::fs::read_dir(plain_missing.path())
            .expect("dir")
            .count(),
        0
    );

    let server_conflict = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, CONFLICTING_SECOND_MAP)),
            ("/k1.bin", (200, K1.as_slice())),
            ("/k2.bin", (200, K2.as_slice())),
            ("/init.mp4", (200, b"init".as_slice())),
            ("/one.m4s", (200, b"one".as_slice())),
            ("/two.m4s", (200, b"two".as_slice())),
        ]),
        9,
    );
    let url_conflict = server_conflict.url.join("master.m3u8").expect("master");
    let drm_conflict_dir = TempDir::new().expect("drm conflict temp");
    let drm_conflict = hydrate(
        &BuildContext::new(drm_conflict_dir.path(), "drm"),
        &url_conflict,
        &options(),
    )
    .expect("hydrate conflicting map");
    let flat_conflict = flatten(&url_conflict, &options())
        .expect_err("flatten must fail on repeated EXT-X-MAP with different cipher");
    drop(server_conflict.finish());
    assert!(matches!(
        flat_conflict,
        HydrateError::ConflictingCipher { .. }
    ));

    let plain_conflict = TempDir::new().expect("plain conflict temp");
    let decrypt_conflict = decrypt_bundle(
        &BuildContext::new(plain_conflict.path(), "plain"),
        &drm_conflict,
    )
    .expect_err("decrypt_bundle must fail on repeated EXT-X-MAP with different cipher");
    assert!(matches!(
        decrypt_conflict,
        HydrateError::ConflictingCipher { .. }
    ));
    assert_eq!(
        std::fs::read_dir(plain_conflict.path())
            .expect("dir")
            .count(),
        0
    );
}

#[kithara::test(native, flash(false))]
fn decrypt_bundle_preserves_media_segment_named_dot_key() {
    const KEY: [u8; 16] = *b"0123456789abcdef";
    const IV: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
    const MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nv1.m3u8\n";
    const V1: &[u8] = b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXT-X-KEY:METHOD=AES-128,URI=\"enc.key\",IV=0x00000000000000000000000000000001\n\
        #EXTINF:4,\nseg.key\n#EXT-X-ENDLIST\n";

    let enc_seg: &'static [u8] =
        Box::leak(encrypt_aes128_cbc(KEY, IV, b"payload-in-dot-key").into_boxed_slice());
    let server = TestServer::new(
        HashMap::from([
            ("/master.m3u8", (200, MASTER)),
            ("/v1.m3u8", (200, V1)),
            ("/enc.key", (200, KEY.as_slice())),
            ("/seg.key", (200, enc_seg)),
        ]),
        4,
    );
    let master_url = server.url.join("master.m3u8").expect("master");
    let store_dir = TempDir::new().expect("temp store");
    let drm_bytes = hydrate(
        &BuildContext::new(store_dir.path(), "drm"),
        &master_url,
        &options(),
    )
    .expect("hydrate drm");
    drop(server.finish());

    let plain_bytes = decrypt_bundle(&BuildContext::new(store_dir.path(), "plain"), &drm_bytes)
        .expect("decrypt media segment named seg.key");
    let drm: Manifest =
        toml::from_str(std::str::from_utf8(&drm_bytes).expect("utf8")).expect("drm manifest");
    let plain: Manifest =
        toml::from_str(std::str::from_utf8(&plain_bytes).expect("utf8")).expect("plain manifest");
    assert_eq!(drm.resources.len(), 4);
    assert_eq!(plain.resources.len(), 3);

    let media = plain
        .resources
        .iter()
        .find(|resource| resource.content_type != "application/vnd.apple.mpegurl")
        .expect("decrypted media named .key must be kept");
    assert_eq!(
        std::fs::read(store_dir.path().join(&media.file)).expect("read decrypted seg.key"),
        b"payload-in-dot-key"
    );
}

#[kithara::test(native, flash(false))]
fn auth_failure_names_the_variable_without_leaking_the_query() {
    let server = TestServer::new(
        HashMap::from([("/master.m3u8", (401, b"denied".as_slice()))]),
        1,
    );
    let master_url = server
        .url
        .join("master.m3u8?token=must-not-leak")
        .expect("master URL");
    let temp = TempDir::new().expect("temporary store");
    let context = BuildContext::new(temp.path(), "bundle");

    let error = hydrate(&context, &master_url, &options()).expect_err("401 must fail");
    let message = error.to_string();
    drop(server.finish());

    assert!(matches!(error, HydrateError::AuthStatus { .. }));
    assert!(message.contains("TEST_TOKEN"));
    assert!(!message.contains("must-not-leak"));
}

#[kithara::test(native, flash(false))]
fn server_failure_does_not_blame_credentials() {
    let server = TestServer::new(
        HashMap::from([("/master.m3u8", (500, b"failed".as_slice()))]),
        1,
    );
    let master_url = server.url.join("master.m3u8").expect("master URL");
    let temp = TempDir::new().expect("temporary store");
    let context = BuildContext::new(temp.path(), "bundle");

    let error = hydrate(&context, &master_url, &options()).expect_err("500 must fail");
    let message = error.to_string();
    drop(server.finish());

    assert!(matches!(error, HydrateError::Status { .. }));
    assert!(!message.contains("TEST_TOKEN"));
    assert!(!message.contains("refresh"));
}

#[kithara::test(native, flash(false))]
fn rejects_live_and_sample_aes_playlists() {
    for (playlist, expected) in [
        (
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\none.m4s\n".as_slice(),
            "not VOD",
        ),
        (
            b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXTINF:4,\none.m4s\n#EXT-X-ENDLIST\n".as_slice(),
            "SAMPLE-AES",
        ),
    ] {
        let server = TestServer::new(
            HashMap::from([
                (
                    "/master.m3u8",
                    (
                        200,
                        b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nmedia.m3u8\n"
                            .as_slice(),
                    ),
                ),
                ("/media.m3u8", (200, playlist)),
            ]),
            2,
        );
        let master_url = server.url.join("master.m3u8").expect("master URL");
        let temp = TempDir::new().expect("temporary store");
        let context = BuildContext::new(temp.path(), "bundle");

        let error = hydrate(&context, &master_url, &options()).expect_err(expected);
        drop(server.finish());

        assert!(error.to_string().contains(expected), "{error}");
    }
}
