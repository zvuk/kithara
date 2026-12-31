use kithara::{decode::DecoderBackend, platform::time::Duration};
use kithara_integration_tests::{TestServerHelper, mixed_encrypted, mixed_plain, served_mp3};
use kithara_test_utils::{TestTempDir, temp_dir};
use packaged::{
    create_manual_packaged_abr_fixture, create_packaged_abr_fixture, create_sine_switch_fixture,
};
use url::Url;

use super::abr_playback::{packaged, seek};

#[kithara::test(tokio, native, serial, timeout(Long), hang_timeout_secs(3))]
async fn abr_switch_on_production_ladder_does_not_hang(
    temp_dir: TestTempDir,
    #[future(awt)] mixed_plain: (TestServerHelper, Url),
) {
    packaged::abr_switch_on_production_ladder_does_not_hang(temp_dir, mixed_plain).await;
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(3),
    tracing("kithara_abr=debug,kithara_audio=debug,kithara_hls=debug,kithara_stream=debug"),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn packaged_abr_switch_keeps_player_continuity(
    temp_dir: TestTempDir,
    #[future(awt)] create_packaged_abr_fixture: (TestServerHelper, Url),
) {
    packaged::packaged_abr_switch_keeps_player_continuity(temp_dir, create_packaged_abr_fixture)
        .await;
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    tracing(
        "kithara_abr=debug,kithara_audio=debug,kithara_hls=debug,kithara_render=debug,kithara_stream=debug"
    )
)]
async fn resampled_abr_switch_after_pause_resume_completes_without_render_failure(
    temp_dir: TestTempDir,
    #[future(awt)] create_manual_packaged_abr_fixture: (TestServerHelper, Url),
) {
    packaged::resampled_abr_switch_after_pause_resume_completes_without_render_failure(
        temp_dir,
        create_manual_packaged_abr_fixture,
    )
    .await;
}

#[kithara::test(tokio, native, serial, timeout(Heavy), hang_timeout_secs(5))]
async fn manual_cross_codec_switch_sustains_post_switch_playback(
    temp_dir: TestTempDir,
    #[future(awt)] mixed_plain: (TestServerHelper, Url),
) {
    packaged::manual_cross_codec_switch_sustains_post_switch_playback(temp_dir, mixed_plain).await;
}

#[kithara::test(
    tokio,
    multi_thread,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
#[case::abr_switch_sw(platform = not(android), DecoderBackend::Symphonia, 1)]
#[case::abr_switch_hw(platform = apple, DecoderBackend::Apple, 1)]
#[case::abr_switch_android(platform = android, DecoderBackend::default(), 1)]
#[case::codec_switch_sw(platform = not(android), DecoderBackend::Symphonia, 2)]
#[case::codec_switch_hw(platform = apple, DecoderBackend::Apple, 2)]
#[case::codec_switch_android(platform = android, DecoderBackend::default(), 2)]
async fn manual_switch_keeps_pcm_continuity(
    #[case] backend: DecoderBackend,
    #[case] target: usize,
    #[future(awt)] create_sine_switch_fixture: (TestServerHelper, Url),
) {
    packaged::manual_switch_keeps_pcm_continuity(create_sine_switch_fixture, backend, target).await;
}

#[kithara::test(tokio, native, serial, timeout(Long), hang_timeout_secs(5))]
#[case::drm_abr_auto_sw(platform = not(android), true, true, DecoderBackend::Symphonia, mixed_encrypted().await)]
#[case::drm_abr_auto_android(platform = android, true, true, DecoderBackend::default(), mixed_encrypted().await)]
#[case::drm_abr_auto_hw(platform = apple, true, true, DecoderBackend::Apple, mixed_encrypted().await)]
#[case::hls_abr_auto_sw(platform = not(android), false, true, DecoderBackend::Symphonia, mixed_plain().await)]
#[case::hls_abr_auto_android(platform = android, false, true, DecoderBackend::default(), mixed_plain().await)]
#[case::hls_abr_auto_hw(platform = apple, false, true, DecoderBackend::Apple, mixed_plain().await)]
#[case::drm_manual_v0_sw(platform = not(android), true, false, DecoderBackend::Symphonia, mixed_encrypted().await)]
#[case::drm_manual_v0_android(platform = android, true, false, DecoderBackend::default(), mixed_encrypted().await)]
#[case::drm_manual_v0_hw(platform = apple, true, false, DecoderBackend::Apple, mixed_encrypted().await)]
#[case::hls_manual_v0_sw(platform = not(android), false, false, DecoderBackend::Symphonia, mixed_plain().await)]
#[case::hls_manual_v0_android(platform = android, false, false, DecoderBackend::default(), mixed_plain().await)]
#[case::hls_manual_v0_hw(platform = apple, false, false, DecoderBackend::Apple, mixed_plain().await)]
async fn stream_continues_after_seek(
    temp_dir: TestTempDir,
    #[case] encrypted: bool,
    #[case] abr_auto: bool,
    #[case] backend: DecoderBackend,
    #[case] prepared: (TestServerHelper, Url),
) {
    seek::stream_continues_after_seek(temp_dir, encrypted, abr_auto, backend, prepared).await;
}

#[kithara::test(tokio, native, serial, timeout(Long), hang_timeout_secs(3))]
async fn fixed_variant_on_production_ladder_plays_without_hang(
    temp_dir: TestTempDir,
    #[future(awt)] mixed_plain: (TestServerHelper, Url),
) {
    seek::fixed_variant_on_production_ladder_plays_without_hang(temp_dir, mixed_plain).await;
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(5),
    platform = [default, android],
    tracing("kithara_audio=warn,kithara_hls=warn,symphonia_format_isomp4=warn")
)]
#[case::drm(true, mixed_encrypted().await)]
#[case::hls(false, mixed_plain().await)]
async fn seek_after_eof_mmap_produces_samples(
    temp_dir: TestTempDir,
    #[case] encrypted: bool,
    #[case] prepared: (TestServerHelper, Url),
) {
    seek::seek_after_eof_mmap_produces_samples(temp_dir, encrypted, prepared).await;
}

#[kithara::test(tokio, native, serial, timeout(Long), hang_timeout_secs(5))]
async fn mp3_stream_continues_after_seek(
    temp_dir: TestTempDir,
    #[future(awt)] served_mp3: (TestServerHelper, Url),
) {
    seek::mp3_stream_continues_after_seek(temp_dir, served_mp3).await;
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(3),
    tracing("kithara_abr=debug,kithara_abr_seek=debug,kithara_audio=info,kithara_hls=info"),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn abr_frozen_during_seek_resumes_after(temp_dir: TestTempDir) {
    seek::abr_frozen_during_seek_resumes_after(temp_dir, false).await;
}

// The joined worker must delay the next PCM read by over one second of wall time.
#[kithara::test(
    tokio,
    native,
    serial,
    flash(false),
    timeout(Long),
    hang_timeout_secs(3),
    tracing("kithara_abr=debug,kithara_abr_seek=debug,kithara_audio=info,kithara_hls=info")
)]
async fn abr_seek_reads_stay_live_while_real_work_delays_pacing(temp_dir: TestTempDir) {
    seek::abr_frozen_during_seek_resumes_after(temp_dir, true).await;
}

#[kithara::test(native, flash(false), timeout(Long), hang_timeout_secs(3))]
#[should_panic(expected = "no progress for 1s")]
fn abr_pcm_read_budget_rejects_a_late_return() {
    seek::read_abr_chunk("deliberately late PCM read".to_owned(), || {
        kithara_test_utils::test::wall_sleep(Duration::from_millis(1100));
    });
}
