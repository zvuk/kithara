use std::{io::Cursor, sync::Once};

use kithara::{
    decode::{DecoderBackend, DecoderConfig, DecoderFactory},
    platform::tokio::task::spawn_blocking,
    resampler::NoResamplerBackend,
};
use kithara_test_fixtures::{SignalAsset, assets::by_name};

use crate::bufpool_ext::pools;

/// Initializes the native AAC path before a fixture starts its progress deadline.
///
/// Converter construction is a synchronous `AudioToolbox` first-use load, so it
/// runs on the blocking pool: a caller on a tokio poll thread would otherwise
/// stall that poll past the no-block budget.
pub async fn warm_if_apple(backend: DecoderBackend) {
    if matches!(backend, DecoderBackend::Apple) {
        spawn_blocking(ensure_apple_decoder_warm)
            .await
            .expect("the native Apple decoder warm-up completes");
    }
}

/// Opens a real AAC decoder once per process, including ESDS `FormatList` discovery.
///
/// Converter construction alone does not initialize format discovery. The
/// production ADTS and fragmented-MP4 paths both resolve their AAC configuration
/// through that discovery before constructing their converter.
pub fn ensure_apple_decoder_warm() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let asset = by_name(SignalAsset::AAC_SAW_1S.name()).expect("registered AAC warmup fixture");
        let config = DecoderConfig::<NoResamplerBackend, _>::builder()
            .backend(DecoderBackend::Apple)
            .pools(pools())
            .build();
        let decoder =
            DecoderFactory::create_with_probe(Cursor::new(asset.bytes()), Some("aac"), config)
                .expect("the native AAC format discovery and converter initialize");
        drop(decoder);
    });
}
