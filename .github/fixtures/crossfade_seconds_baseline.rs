// Injected only into the pinned pre-musical-duration Render checkout by CI.
// That API accepts seconds only. Four seconds is the launch-time equivalent
// of two 4/4 bars at 120 BPM; it cannot represent their later tempo change.
mod original_seconds_only_contract {
    use std::num::NonZeroU32;

    use kithara_test_utils::kithara;

    use crate::{CrossfadeCurve, CrossfadeSettings, rt::track::fade::TrackFade};

    fn render(seconds: f32, block: usize) -> Vec<f32> {
        let rate = NonZeroU32::new(1_000).expect("nonzero rate");
        let settings = CrossfadeSettings {
            duration: seconds,
            curve: CrossfadeCurve::Linear,
            depth: 1.0,
            position: 0.5,
        };
        let mut fade = TrackFade::default();
        fade.fade_in(settings, rate);
        let mut take = Vec::new();
        while take.len() < 6_101 {
            let count = block.min(6_101 - take.len());
            let mut left = vec![1.0; count];
            let mut right = left.clone();
            let mut out = vec![0.0; count];
            let mut other = out.clone();
            fade.mix_range(
                &mut [&mut left, &mut right],
                &mut [&mut out, &mut other],
                0..count,
            );
            assert_eq!(out, other);
            take.extend(out);
            fade.advance(count);
        }
        assert!(fade.settled());
        take
    }

    #[kithara::test]
    fn original_seconds_only_fails_the_mid_block_beat_gain() {
        for block in [127, 513] {
            // Frame 2000 lies inside both callback partitions. Independently
            // integrate 2 beats/s before it and the 5 ms approach to 1 after.
            let take = render(4.0, block);
            let elapsed = 0.001_f64;
            let beat = 4.0 + elapsed + 0.005 * (1.0 - (-elapsed / 0.005).exp());
            assert!(
                (f64::from(take[2_001]) - beat / 8.0).abs() < 1.0e-7,
                "BASELINE_RED_BEAT_GAIN: frame 2001: {} != {}",
                take[2_001],
                beat / 8.0
            );
        }
    }

    #[kithara::test]
    fn original_seconds_only_fails_the_beat_endpoint() {
        for block in [127, 513] {
            let take = render(4.0, block);
            assert_eq!(
                take.iter().position(|&gain| gain == 1.0),
                Some(5_995),
                "BASELINE_RED_BEAT_ENDPOINT"
            );
        }
    }

    #[kithara::test]
    fn original_seconds_only_preserves_the_seconds_control() {
        let mut takes = Vec::new();
        for block in [127, 513] {
            let take = render(5.0, block);
            for (frame, &gain) in take.iter().enumerate() {
                let frame = u32::try_from(frame).expect("small frame");
                let expected = (f64::from(frame) / 4_999.0).min(1.0);
                assert!((f64::from(gain) - expected).abs() < 1.0e-7);
            }
            assert_eq!(take.iter().position(|&gain| gain == 1.0), Some(4_999));
            takes.push(take);
        }
        assert_eq!(takes[0], takes[1]);
    }
}
