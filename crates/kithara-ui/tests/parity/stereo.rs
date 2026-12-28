use kithara_test_utils::kithara;

use super::{
    BUCKET_COUNT, HEIGHT, HostBackend, ROI_X_END, ROI_X_START, ScrollApp, ScrollFixture,
    ScrollHarness, WaveBands, WaveBucket,
};

#[kithara::test(timeout(Long))]
#[case::iced_1x(HostBackend::Iced, 1)]
#[case::iced_2x(HostBackend::Iced, 2)]
#[case::vello_1x(HostBackend::Vello, 1)]
#[case::vello_2x(HostBackend::Vello, 2)]
fn stereo_wave_mode_switch_updates_only_the_nonzero_channel(
    #[case] backend: HostBackend,
    #[case] scale: u32,
) {
    let fixture = ScrollFixture::new();
    let app = ScrollApp::new(
        vec![
            WaveBucket {
                left: [255, 192, 64, 24],
                right: [0; 4]
            };
            BUCKET_COUNT
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
    );
    let mut harness = ScrollHarness::new(&fixture, backend, scale, app);
    let three = harness.render_at(0.48);
    harness.ui.app().bands.set(WaveBands::Four);
    let four = harness.render_at(0.48);
    assert!(
        three != four,
        "the displayed band colours must follow the new mode"
    );

    let width = harness.phys_width();
    let from_y = usize::try_from((HEIGHT / 2 + 8) * scale).unwrap();
    let to_y = usize::try_from((HEIGHT - 6) * scale).unwrap();
    let from_x = ROI_X_START * usize::try_from(scale).unwrap();
    let to_x = ROI_X_END * usize::try_from(scale).unwrap();
    for y in from_y..to_y {
        let start = (y * width + from_x) * 4;
        let end = (y * width + to_x) * 4;
        assert!(
            three[start..end] == four[start..end],
            "a left-only waveform must not paint bands below the axis"
        );
    }

    harness.ui.app().bands.set(WaveBands::Three);
    let restored = harness.render_at(0.48);
    assert_eq!(
        restored.len(),
        three.len(),
        "returning to the same mode must preserve frame dimensions"
    );
    let pixels = three.as_chunks::<4>().0;
    let restored = restored.as_chunks::<4>().0;
    for (idx, (before, after)) in pixels.iter().zip(restored).enumerate() {
        assert!(
            before.iter().zip(after).all(|(&a, &b)| a.abs_diff(b) <= 1),
            "returning to the same mode must restore the same paused picture \
             (device px {},{}: {before:?} -> {after:?})",
            idx % width,
            idx / width,
        );
    }
}
