<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-hls.svg)](https://crates.io/crates/kithara-hls)
[![docs.rs](https://docs.rs/kithara-hls/badge.svg)](https://docs.rs/kithara-hls)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-hls

HLS (HTTP Live Streaming) orchestration for VOD and live radio: playlist parsing, segment fetching, adaptive-bitrate decisions, cross-codec variant switching, AES-128-CBC decryption, and persistent caching. Implements `kithara_stream::StreamType` for use with `Stream<Hls<S>>`, backed by an application-owned `PoolRegion<S>`.

## Usage

`parse_master_playlist` parses an M3U8 master playlist in memory into variants
and bandwidths:

```rust
use kithara_hls::parse_master_playlist;

let m3u8 = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=320000\nhigh.m3u8\n";
let master = parse_master_playlist(m3u8).expect("valid master playlist");
assert_eq!(master.variants.len(), 2);
assert_eq!(master.variants[0].bandwidth, Some(128_000));
assert_eq!(master.variants[1].bandwidth, Some(320_000));
```

Opening a full `Stream<Hls<AppPools>>` fetches remote playlists and segments over
HTTP, so the full setup below is marked `no_run`:

```rust,no_run
use kithara_assets::AssetStore;
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_download::Downloader;
use kithara_hls::{Hls, HlsConfig};
use kithara_stream::Stream;
use url::Url;

#[derive(Pool)]
struct AppPools { bytes: PoolSlot<u8> }

async fn open_hls(master_playlist_url: Url, downloader: Downloader) -> Result<Stream<Hls<AppPools>>, Box<dyn std::error::Error>> {
    let pools = AppPools::builder(OverallBudget(64 * 1024 * 1024))
        .bytes(PoolConfig::builder().max_buffers(128).build())
        .build()?;
    let store = AssetStore::builder(pools.clone()).build();
    let config = HlsConfig::for_url(master_playlist_url)
        .store(store)
        .downloader(downloader)
        .pools(pools)
        .build();
    Ok(Stream::<Hls<AppPools>>::new(config).await?)
}
```

`HlsConfig<S>` is a [`bon`](https://crates.io/crates/bon) builder. Start with `HlsConfig::for_url(url)`, set the required shared Downloader with `.downloader(downloader)`, asset store with `.store(store)` and its matching region with `.pools(pools)`, then call `.build()`. Both values use the same schema `S`; cloned regions retain one shared hard budget. The same chain accepts key options, cache discriminator, cancel token, and event bus, plus the streaming knobs that do not depend on `S` — `size_probe_method`, `download_batch_size`, `acquire_attempt_budget`, the ephemeral-cache bounds, `event_channel_capacity`, and `look_ahead_bytes` — as setters of their own.

Open media playlists have unknown duration and byte length. Playback waits at
window boundaries until refreshed segments arrive; only `EXT-X-ENDLIST` closes
the timeline. Live metadata retention uses `ephemeral_cache_max_media_window`,
with room for at least one advertised window plus one predecessor for decoder
preroll. A held reader backpressures catalogue publication at that bound; the
reader's byte coordinates remain valid and refresh continues when it advances.
An advertised live media segment may precede its body publication. A 404 waits
for a newer admitted playlist: a still-advertised resource returns to the fetch
plan, while an expired resource fails. Unchanged playlists and cache eviction
do not rearm that wait. Init resources and finite-media 404s remain terminal.
Disjoint newer windows are ordered by program date/time or media sequence and
appended without manufacturing samples for the missed interval. A new source refreshes masters whose cached media playlists
are incomplete or absent, so live session references are not reused. Masters
backed by complete cached media playlists retain persistent VOD reuse.
Live masters and media playlists stay in memory, including the final `EXT-X-ENDLIST` snapshot of a source opened as live. Once any rendition is live,
segments and keys use a source-local bounded memory store even when the caller
configured disk storage. A master is persisted only after every referenced
media playlist is confirmed complete.

## Key Types

- `Hls<S>` - zero-sized `StreamType` marker for HLS streams using schema `S`.
- `HlsConfig<S>` / `KeyOptions` - bon-builder stream configuration and DRM key-resolution options.
- `HlsSource<S>` - the `Source` implementation that `Stream<Hls<S>>` wraps.
- `KeyStore`, `PlaylistCache` — AES-128 key coordination and parsed-playlist cache.
- `parse_master_playlist`, `parse_media_playlist` — standalone playlist parsers.
- `HlsError` / `HlsResult` — crate error type and result alias.

`HlsCoord` and `HlsPeer` are internal orchestration types. Re-exports cover the
ABR mode plus DRM key-processor registry types used to configure encrypted HLS.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-hls) for detailed contracts, invariants, and internals.
