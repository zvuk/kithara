use super::fixtures::*;

#[kithara::test(tokio)]
async fn initial_prepared_profile_reduces_duration_before_the_first_pcm() {
    let extent = extent(Some(Duration::from_secs(1)), 0, true);
    let mut source = physical_source_with_mode(extent, GaplessMode::CodecPriming).await;
    // Construction published the raw length before the prepared trim became available.
    source.playhead.set_duration(Some(Duration::from_secs(1)));
    assert!(source.native_pcm_basis().is_none());
    source.prepare_deferred();
    assert!(source.native_pcm_basis().is_none());
    assert_eq!(source.playhead.duration(), Some(Duration::from_millis(952)));
    let first = first_chunk(&mut source).await;
    assert_eq!(first.meta.frame_offset, 17);
    source.playhead.set_duration(Some(Duration::from_secs(1)));
    source.prepare_deferred();
    assert_eq!(source.playhead.duration(), Some(Duration::from_secs(1)));
    source
        .seek(Duration::from_millis(500))
        .expect("seek after playback started");
    let _ = first_chunk(&mut source).await;
    assert_eq!(source.playhead.duration(), Some(Duration::from_secs(1)));
}
