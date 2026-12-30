use kithara_audio_cache::{AudioCache, AudioCacheConfig, TrackScope};
use kithara_platform::{CancelScope, sync::Arc, time::Duration};
use kithara_stream::SourcePhase;
use kithara_test_fixtures::unit_fixtures::{RoutePcm, route_pcm};
use kithara_test_utils::kithara;

use super::fixtures::route_signal_source;
use crate::{
    Audio, AudioCacheExt, AudioControl, AudioRead, AudioReadError, ChunkOutcome, FailureSource,
    TrackFailureKind, consts, test_pools::pools,
};

#[kithara::test(tokio)]
async fn stream_cancellation_preempts_cached_audio(route_pcm: RoutePcm) {
    let fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let (scope, spec) = (CancelScope::new(None), fixture.source.decode.output_spec());
    let playhead = Arc::clone(&fixture.source.playhead);
    let audio = Audio::with_source(fixture.source, spec, playhead, None, &scope.token());
    let cfg = AudioCacheConfig::new(32_768, consts::ROUTE_CHUNK_FRAMES);
    let cache = AudioCache::try_new::<f32>(cfg, pools(), &scope.token()).unwrap();
    let mut r = cache.wrap_reader(audio, TrackScope::new(1)).unwrap();
    assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
    assert!(r.open_rt_reader().page(0).is_ok());
    *fixture.phase.lock() = SourcePhase::Cancelled;
    assert!(!scope.token().is_cancelled());
    let cancelled = FailureSource::Producer {
        failure: TrackFailureKind::SourceCancelled,
    };
    assert!(
        matches!(r.seek(Duration::ZERO), Err(AudioReadError::Stream { source, .. }) if source == cancelled)
    );
    assert!(r.read(&mut [0.; 2]).is_err() && r.pin_window(0..1).is_err());
}
