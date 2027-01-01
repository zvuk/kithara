use kithara_test_utils::kithara;

use super::{BarParts, Rect};

#[kithara::test]
#[case::narrow((40.0, 40.0, 40.0), 50.0, 1.0, (0.0, 16.0, 16.0))]
#[case::long_labels((100.0, 300.0, 100.0), 60.0, 0.0, (0.0, 12.0, 12.0))]
#[case::fits((20.0, 30.0, 40.0), 100.0, 0.0, (10.0, 20.0, 40.0))]
fn bar_buttons_stay_inside_their_frame(
    #[case] modes: (f32, f32, f32),
    #[case] width: f32,
    #[case] line: f32,
    #[case] expected: (f32, f32, f32),
) {
    let parts = BarParts {
        modes: vec![modes.0, modes.1, modes.2],
        line,
    };
    let bounds = Rect {
        x: 10.0,
        y: 20.0,
        w: width,
        h: 16.0,
    };
    let (bar, buttons) = parts.split(bounds);
    let (bar_w, first, last) = expected;
    assert!((bar.w - bar_w).abs() < 1e-4, "{}", bar.w);
    assert!((buttons[0].w - first).abs() < 1e-4, "{}", buttons[0].w);
    assert!((buttons[2].w - last).abs() < 1e-4, "{}", buttons[2].w);
    let right = bounds.x + bounds.w - line;
    assert!(bar.x + bar.w <= right);
    for button in &buttons {
        assert!(button.x >= bounds.x + line && button.x + button.w <= right);
    }
}
