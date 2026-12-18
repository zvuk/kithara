use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};

use arc_swap::ArcSwap;
use axum::{
    Router,
    extract::{ConnectInfo, Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use kithara_platform::{
    CancelToken,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, WallInstant},
    tokio::{net::TcpListener as TokioListener, runtime::Builder as RuntimeBuilder},
};
use tower_http::cors::CorsLayer;

use crate::{BroadcastError, BroadcastResult, window::PlaylistSnapshot};

const MAX_TRACKED_PEERS: usize = 256;
const LISTENER_WINDOW: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
pub(crate) struct ListenerTracker {
    peers: Vec<(IpAddr, WallInstant)>,
}

impl ListenerTracker {
    fn prune(&mut self, now: WallInstant) {
        self.peers
            .retain(|(_, seen)| now.saturating_duration_since(*seen) <= LISTENER_WINDOW);
    }

    fn record(&mut self, ip: IpAddr, now: WallInstant) {
        self.prune(now);
        if let Some((_, seen)) = self.peers.iter_mut().find(|(peer, _)| *peer == ip) {
            *seen = now;
            return;
        }
        if self.peers.len() >= MAX_TRACKED_PEERS
            && let Some(oldest) = self
                .peers
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(index, _)| index)
        {
            self.peers.swap_remove(oldest);
        }
        self.peers.push((ip, now));
    }

    fn active_count(&mut self, now: WallInstant) -> u32 {
        self.prune(now);
        u32::try_from(self.peers.len()).unwrap_or(u32::MAX)
    }
}

/// Local address the kernel would use to reach a documentation-range peer.
///
/// Connecting a UDP socket selects a route and does not transmit a datagram.
pub(crate) fn resolve_lan_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    let primary = SocketAddr::from(([192, 0, 2, 1], 80));
    let fallback = SocketAddr::from(([10, 255, 255, 255], 1));
    if socket.connect(primary).is_err() && socket.connect(fallback).is_err() {
        return None;
    }
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

pub(crate) fn reachable_url_addr(
    bind_addr: SocketAddr,
    resolved_lan: Option<IpAddr>,
) -> SocketAddr {
    if !bind_addr.ip().is_unspecified() {
        return bind_addr;
    }
    match resolved_lan {
        Some(lan) if !lan.is_loopback() && !lan.is_unspecified() => {
            SocketAddr::new(lan, bind_addr.port())
        }
        _ => bind_addr,
    }
}

pub(crate) fn format_master_url(addr: SocketAddr) -> String {
    format!("http://{addr}/master.m3u8")
}

#[derive(Debug)]
pub(crate) struct Origin {
    pub(crate) master: Arc<str>,
    pub(crate) snapshot: ArcSwap<PlaylistSnapshot>,
    served_requests: AtomicU64,
    listeners: Mutex<ListenerTracker>,
    last_error: Mutex<Option<Arc<str>>>,
}

impl Origin {
    pub(crate) fn new(master: Arc<str>, snapshot: PlaylistSnapshot) -> Self {
        Self {
            master,
            snapshot: ArcSwap::from_pointee(snapshot),
            served_requests: AtomicU64::new(0),
            listeners: Mutex::new(ListenerTracker::default()),
            last_error: Mutex::new(None),
        }
    }

    pub(crate) fn record_request(&self, peer: IpAddr) {
        self.served_requests.fetch_add(1, Ordering::Release);
        self.listeners.lock().record(peer, WallInstant::now());
    }

    pub(crate) fn active_listeners(&self) -> u32 {
        self.listeners.lock().active_count(WallInstant::now())
    }

    pub(crate) fn served_requests(&self) -> u64 {
        self.served_requests.load(Ordering::Acquire)
    }

    pub(crate) fn set_last_error(&self, message: impl Into<Arc<str>>) {
        *self.last_error.lock() = Some(message.into());
    }

    pub(crate) fn last_error(&self) -> Option<Arc<str>> {
        self.last_error.lock().clone()
    }
}

pub(crate) fn start(
    bind: SocketAddr,
    origin: Arc<Origin>,
    token: CancelToken,
) -> BroadcastResult<SocketAddr> {
    let listener =
        TcpListener::bind(bind).map_err(|source| BroadcastError::Bind { source, addr: bind })?;
    let addr = listener
        .local_addr()
        .and_then(|addr| listener.set_nonblocking(true).map(|()| addr))
        .map_err(|source| BroadcastError::Bind { source, addr: bind })?;

    std::thread::Builder::new()
        .name(consts::THREAD.to_owned())
        .spawn(move || serve(listener, origin, token))
        .map_err(|source| BroadcastError::Serve { addr, source })?;
    Ok(addr)
}

pub(crate) fn master_playlist(bit_rate: u64) -> String {
    let bandwidth = bit_rate + bit_rate / consts::BANDWIDTH_MARGIN;
    format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:3\n\
         #EXT-X-STREAM-INF:BANDWIDTH={bandwidth},CODECS=\"mp4a.40.2\"\n\
         {}\n",
        consts::MEDIA_PLAYLIST
    )
}

mod consts {
    pub(super) const BANDWIDTH_MARGIN: u64 = 20;
    pub(super) const MEDIA_PLAYLIST: &str = "v/0/live.m3u8";
    pub(super) const PLAYLIST_TYPE: &str = "application/vnd.apple.mpegurl";
    pub(super) const SEGMENT_SUFFIX: &str = ".aac";
    pub(super) const SEGMENT_TYPE: &str = "audio/aac";
    pub(super) const THREAD: &str = "kithara-broadcast-origin";
}

fn serve(listener: TcpListener, origin: Arc<Origin>, token: CancelToken) {
    let runtime = match RuntimeBuilder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "the broadcast origin has no runtime");
            origin.set_last_error(error.to_string());
            return;
        }
    };

    runtime.block_on(async move {
        let listener = match TokioListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::error!(%error, "the broadcast origin cannot take its socket");
                origin.set_last_error(error.to_string());
                return;
            }
        };
        let router = Router::new()
            .route("/master.m3u8", get(master))
            .route("/v/0/live.m3u8", get(live))
            .route("/v/0/seg/{name}", get(segment))
            .layer(CorsLayer::permissive())
            .with_state(Arc::clone(&origin));

        let served = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move { token.cancelled().await })
        .await;
        if let Err(error) = served {
            tracing::error!(%error, "the broadcast origin stopped serving");
            origin.set_last_error(error.to_string());
        }
    });
}

async fn master(
    State(origin): State<Arc<Origin>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    origin.record_request(peer.ip());
    playlist(&origin.master)
}

async fn live(
    State(origin): State<Arc<Origin>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Response {
    origin.record_request(peer.ip());
    let snapshot = origin.snapshot.load();
    if snapshot.segments.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    playlist(&snapshot.playlist)
}

async fn segment(
    State(origin): State<Arc<Origin>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
) -> Response {
    origin.record_request(peer.ip());
    let seq = name
        .strip_suffix(consts::SEGMENT_SUFFIX)
        .and_then(|seq| seq.parse().ok());
    let bytes = seq.and_then(|seq| origin.snapshot.load().segment(seq));

    bytes.map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |bytes| ([(header::CONTENT_TYPE, consts::SEGMENT_TYPE)], bytes).into_response(),
    )
}

fn playlist(text: &str) -> Response {
    (
        [
            (header::CONTENT_TYPE, consts::PLAYLIST_TYPE),
            (header::CACHE_CONTROL, "no-store"),
        ],
        text.to_owned(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use kithara_platform::time::{Duration, WallInstant};
    use kithara_test_utils::kithara;

    use super::{
        LISTENER_WINDOW, ListenerTracker, MAX_TRACKED_PEERS, format_master_url, reachable_url_addr,
    };

    fn peer(index: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(index + 1))
    }

    #[kithara::test(native)]
    fn reachable_url_and_listener_tracker_enforce_bounds() {
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42));
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
        let unspecified = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080));
        assert_eq!(reachable_url_addr(loopback, Some(lan)), loopback);
        assert_eq!(
            reachable_url_addr(unspecified, Some(lan)),
            SocketAddr::new(lan, 8080)
        );
        assert_eq!(reachable_url_addr(unspecified, None), unspecified);
        assert_eq!(
            format_master_url(SocketAddr::new(lan, 8080)),
            "http://192.168.1.42:8080/master.m3u8"
        );
        assert_eq!(
            format_master_url(SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 8080))),
            "http://[2001:db8::1]:8080/master.m3u8"
        );

        let now = WallInstant::now();
        let mut tracker = ListenerTracker::default();
        tracker.record(peer(0), now);
        let refreshed = now + Duration::from_secs(10);
        tracker.record(peer(0), refreshed);
        tracker.record(peer(1), refreshed);
        assert_eq!(tracker.active_count(refreshed + LISTENER_WINDOW), 2);
        assert_eq!(
            tracker.active_count(refreshed + LISTENER_WINDOW + Duration::from_nanos(1)),
            0
        );

        let cap = u32::try_from(MAX_TRACKED_PEERS).expect("cap");
        tracker.record(peer(0), now);
        for index in 1..=cap {
            tracker.record(peer(index), refreshed);
        }
        assert_eq!(
            tracker.active_count(now + LISTENER_WINDOW + Duration::from_nanos(1)),
            cap
        );
    }
}
