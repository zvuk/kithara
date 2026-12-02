use std::net::{SocketAddr, TcpListener};

use arc_swap::ArcSwap;
use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use kithara_platform::{
    CancelToken,
    sync::Arc,
    tokio::{net::TcpListener as TokioListener, runtime::Builder as RuntimeBuilder},
};
use tower_http::cors::CorsLayer;

use crate::{BroadcastError, BroadcastResult, window::PlaylistSnapshot};

#[derive(Debug)]
pub(crate) struct Origin {
    pub(crate) master: Arc<str>,
    pub(crate) snapshot: ArcSwap<PlaylistSnapshot>,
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
    if token.is_cancelled() {
        return Ok(addr);
    }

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
    if token.is_cancelled() {
        return;
    }
    let runtime = match RuntimeBuilder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "the broadcast origin has no runtime");
            return;
        }
    };

    runtime.block_on(async move {
        let listener = match TokioListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::error!(%error, "the broadcast origin cannot take its socket");
                return;
            }
        };
        let router = Router::new()
            .route("/master.m3u8", get(master))
            .route("/v/0/live.m3u8", get(live))
            .route("/v/0/seg/{name}", get(segment))
            .layer(CorsLayer::permissive())
            .with_state(origin);

        let served = axum::serve(listener, router)
            .with_graceful_shutdown(async move { token.cancelled().await })
            .await;
        if let Err(error) = served {
            tracing::error!(%error, "the broadcast origin stopped serving");
        }
    });
}

async fn master(State(origin): State<Arc<Origin>>) -> Response {
    playlist(&origin.master)
}

async fn live(State(origin): State<Arc<Origin>>) -> Response {
    let snapshot = origin.snapshot.load();
    if snapshot.segments.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    playlist(&snapshot.playlist)
}

async fn segment(State(origin): State<Arc<Origin>>, Path(name): Path<String>) -> Response {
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
    use std::net::{IpAddr, Ipv4Addr, TcpStream};

    use kithara_test_utils::{bufpool::pools, cancel_token_cancelled, kithara};
    use kithara_worker::{Worker, WorkerConfig};

    use super::*;
    use crate::{config::BroadcastConfig, window::LiveWindow};

    #[kithara::test(native)]
    fn a_cancelled_token_closes_the_origin_listener_without_serving() {
        let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools()).build();
        let window = LiveWindow::new(&config).expect("valid default window");
        let origin = Arc::new(Origin {
            master: Arc::from(master_playlist(config.bit_rate)),
            snapshot: ArcSwap::from_pointee(window.snapshot()),
        });
        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let addr = start(bind, origin, cancel_token_cancelled()).expect("bind loopback listener");

        assert!(
            TcpStream::connect(addr).is_err(),
            "an origin started with a cancelled token must close its listener before returning"
        );
    }
}
