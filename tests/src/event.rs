#[cfg(any(feature = "all", feature = "offline", feature = "wasm"))]
use kithara::queue::{ItemEvent, QueueEvent};
use kithara::{
    abr::AbrEvent,
    assets::AssetEvent,
    audio::{AudioEvent, DecoderEvent},
    download::DownloaderEvent,
    events::{BusEvent, EventSet},
    file::FileEvent,
    hls::{DrmEvent, HlsEvent},
    host::TransportEvent,
    play::PlayerEvent,
};

/// Domains inspected by shared integration-test waits and event predicates.
#[derive(Clone, Debug, EventSet)]
#[non_exhaustive]
pub enum TestEvent {
    Abr(AbrEvent),
    Asset(AssetEvent),
    Audio(AudioEvent),
    Bus(BusEvent),
    Decoder(DecoderEvent),
    Downloader(DownloaderEvent),
    Drm(DrmEvent),
    File(FileEvent),
    Hls(HlsEvent),
    #[cfg(any(feature = "all", feature = "offline", feature = "wasm"))]
    Item(ItemEvent),
    Player(PlayerEvent),
    #[cfg(any(feature = "all", feature = "offline", feature = "wasm"))]
    Queue(QueueEvent),
    Transport(TransportEvent),
}
