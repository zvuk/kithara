use axum::{
    Router,
    body::Body,
    extract::{Path, Query, Request},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use kithara::platform::sync::Arc;
#[cfg(feature = "catalogue-fixtures")]
use kithara_test_fixtures::hls::zvuk_112355726_plain;
use kithara_test_fixtures::{
    assets::by_name,
    hls::{HlsBundle, gapless_drm, gapless_plain, long_drm, long_plain, rss_plain, tones_plain},
};

use crate::test_server_state::TestServerState;

pub(crate) fn router() -> Router<Arc<TestServerState>> {
    let router = Router::new()
        .route("/assets/hls/{*path}", get(plain_hls))
        .route("/assets/drm/{*path}", get(drm_hls))
        .route("/assets/hls-gapless/{*path}", get(plain_gapless_hls))
        .route("/assets/drm-gapless/{*path}", get(drm_gapless_hls))
        .route("/assets/hls-rss/{*path}", get(rss_hls))
        .route("/assets/hls-tones/{*path}", get(tones_hls))
        .route("/streamhq", get(streamhq));
    #[cfg(feature = "catalogue-fixtures")]
    let router = router.route("/assets/hls-zvuk-112355726/{*path}", get(catalogue_hls));
    router
}

async fn plain_hls(Path(path): Path<String>, request: Request) -> Response {
    serve_hls(long_plain(), &path, "/assets/hls", &request)
}

async fn drm_hls(Path(path): Path<String>, request: Request) -> Response {
    serve_hls(long_drm(), &path, "/assets/drm", &request)
}

async fn plain_gapless_hls(Path(path): Path<String>, request: Request) -> Response {
    serve_hls(gapless_plain(), &path, "/assets/hls-gapless", &request)
}

async fn drm_gapless_hls(Path(path): Path<String>, request: Request) -> Response {
    serve_hls(gapless_drm(), &path, "/assets/drm-gapless", &request)
}

async fn rss_hls(Path(path): Path<String>, request: Request) -> Response {
    serve_hls(rss_plain(), &path, "/assets/hls-rss", &request)
}

async fn tones_hls(Path(path): Path<String>, request: Request) -> Response {
    serve_hls(tones_plain(), &path, "/assets/hls-tones", &request)
}

#[cfg(feature = "catalogue-fixtures")]
async fn catalogue_hls(Path(path): Path<String>, request: Request) -> Response {
    match zvuk_112355726_plain() {
        Ok(bundle) => serve_hls(bundle, &path, "/assets/hls-zvuk-112355726", &request),
        Err(error) => (StatusCode::SERVICE_UNAVAILABLE, error.to_string()).into_response(),
    }
}

fn serve_hls(bundle: &HlsBundle, path: &str, prefix: &str, request: &Request) -> Response {
    let route = if path == "master.m3u8" {
        bundle.master_route().to_owned()
    } else {
        format!("/hls/{}", path.trim_start_matches('/'))
    };
    let Some(resource) = bundle.get(&route) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match std::fs::read(resource.path()) {
        Ok(bytes) => {
            let bytes = if route.ends_with(".m3u8") {
                hosted_playlist(bytes, prefix)
            } else {
                bytes
            };
            let mut response = super::range::build_range_response(
                &bytes,
                request.headers(),
                request.method() != axum::http::Method::HEAD,
                true,
                None,
            );
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                resource
                    .content_type()
                    .parse()
                    .expect("prepared resource MIME"),
            );
            response
        }
        Err(error) => {
            tracing::error!(
                %route,
                path = %resource.path().display(),
                %error,
                "generated HLS resource is unreadable"
            );
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn hosted_playlist(bytes: Vec<u8>, prefix: &str) -> Vec<u8> {
    let playlist = String::from_utf8(bytes).expect("prepared playlist is UTF-8");
    playlist
        .replace("/hls/", &format!("{prefix}/"))
        .into_bytes()
}

/// Mirror the production `cdn-edge.zvq.me/track/streamhq?id=*` URL shape:
/// the path carries no file extension, so the only way a client can guess
/// the codec is via the `Content-Type` header on the response. Used by
/// `file_replay_from_warm_cache_mp3_no_extension` to pin that cold-cache
/// reload preserves the mime hint.
///
/// `name` is `{accessor}.{ext}`, the same spelling the `/signal` route takes,
/// so both routes serve one generated body under one name.
async fn streamhq(Query(params): Query<StreamHqQuery>) -> Response {
    let Some((name, _ext)) = params.name.rsplit_once('.') else {
        return (
            StatusCode::BAD_REQUEST,
            format!("`{}` carries no file extension", params.name),
        )
            .into_response();
    };
    let Some(asset) = by_name(name) else {
        return (
            StatusCode::NOT_FOUND,
            format!("no generated asset is named `{name}`"),
        )
            .into_response();
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        asset.entry().content_type.parse().expect("mime"),
    );
    headers.insert(header::ACCEPT_RANGES, "bytes".parse().expect("static"));
    (headers, Body::from(asset.bytes())).into_response()
}

#[derive(serde::Deserialize)]
struct StreamHqQuery {
    name: String,
}

#[cfg(test)]
mod tests {
    use kithara_test_fixtures::hls::{HlsBundle, long_plain, tones_plain};

    use crate::{kithara, test_server::TestServerHelper};

    #[kithara::test]
    fn prepared_playlist_routes_use_the_serving_namespace() {
        let playlist = b"#EXTM3U\n#EXT-X-MAP:URI=\"/hls/init.mp4\"\n\
                         #EXT-X-KEY:METHOD=AES-128,URI=\"/hls/key.bin\"\n\
                         #EXTINF:6.0,\n/hls/segment.m4s\nrelative.m4s\n";
        assert_eq!(
            super::hosted_playlist(playlist.to_vec(), "/assets/hls-zvuk-112355726").as_slice(),
            b"#EXTM3U\n#EXT-X-MAP:URI=\"/assets/hls-zvuk-112355726/init.mp4\"\n\
              #EXT-X-KEY:METHOD=AES-128,URI=\"/assets/hls-zvuk-112355726/key.bin\"\n\
              #EXTINF:6.0,\n/assets/hls-zvuk-112355726/segment.m4s\nrelative.m4s\n"
        );
    }

    #[kithara::test(tokio, flash(false))]
    #[case::long("hls", long_plain())]
    #[case::tones("hls-tones", tones_plain())]
    async fn prepared_hls_routes_preserve_bodies_and_support_ranges(
        #[case] prefix: &str,
        #[case] bundle: &HlsBundle,
    ) {
        let server = TestServerHelper::new().await;
        let client = reqwest::Client::new();
        let master = client
            .get(server.asset(&format!("{prefix}/master.m3u8")))
            .send()
            .await
            .expect("fetch prepared master");
        assert_eq!(master.status(), reqwest::StatusCode::OK);
        assert_eq!(
            master.bytes().await.expect("read prepared master"),
            std::fs::read(bundle.get(bundle.master_route()).expect("master").path())
                .expect("read cached master")
        );

        let (route, resource) = bundle
            .iter()
            .find(|(route, _)| route.ends_with(".m4s"))
            .expect("prepared media segment");
        let expected = std::fs::read(resource.path()).expect("read cached segment");
        let url = server.asset(&format!("{prefix}/{}", route.trim_start_matches("/hls/")));
        let full = client.get(url.clone()).send().await.expect("fetch segment");
        assert_eq!(full.status(), reqwest::StatusCode::OK);
        assert_eq!(full.bytes().await.expect("read segment"), expected);

        let head = client
            .head(url.clone())
            .send()
            .await
            .expect("probe segment");
        assert_eq!(head.status(), reqwest::StatusCode::OK);
        assert_eq!(head.headers()["content-length"], expected.len().to_string());
        assert_eq!(head.headers()["accept-ranges"], "bytes");
        assert_eq!(head.headers()["content-type"], resource.content_type());
        assert!(head.bytes().await.expect("read HEAD body").is_empty());

        let range = client
            .get(url)
            .header("range", "bytes=2-8")
            .send()
            .await
            .expect("fetch segment range");
        assert_eq!(range.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(range.content_length(), Some(7));
        assert_eq!(
            range.headers()["content-range"],
            format!("bytes 2-8/{}", expected.len())
        );
        assert_eq!(
            range.bytes().await.expect("read segment range"),
            &expected[2..9]
        );
    }
}
