use kithara_test_utils::{bufpool::pools, kithara};

use super::{Center, Depth, PhaserConfig, PhaserFeedback};
use crate::{FxSlot, TypedSlot, consts::TEST_RATE};

#[kithara::test]
fn overflow_clears_only_the_failed_stereo_frame() {
    let config = PhaserConfig::builder()
        .center(Center::MIN)
        .depth(Depth::MIN)
        .feedback(PhaserFeedback::checked(0.5).unwrap())
        .build();
    let slot = TypedSlot::<f64, _>::new(config);
    let mut fx = slot.prepare(TEST_RATE, TEST_RATE, &pools()).unwrap();
    let dry = [f64::MAX, f64::MAX, 0.25];
    let [mut left, mut right] = [[0.0; 3]; 2];
    fx.process([&dry; 2], [&mut left, &mut right]);
    assert_eq!(left, right);
    assert!(left[0].is_finite() && left[0] > 0.0);
    assert_eq!(left[1], 0.0);
    assert!(left[2] > 0.0 && left[2] < 0.25);
    fx.reset();
    let split = dry.map(|sample| {
        let [mut a, mut b] = [[0.0]; 2];
        fx.process([&[sample]; 2], [&mut a, &mut b]);
        assert_eq!(a, b);
        a[0]
    });
    assert_eq!(left, split);
}
