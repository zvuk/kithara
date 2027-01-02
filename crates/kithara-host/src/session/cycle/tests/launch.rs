use kithara_signal::{FrameCount, SessionFrame};
use kithara_test_utils::kithara;

use super::{
    super::{
        capacity::CycleLimits,
        event::{CycleReject, DestinationId},
        launch::{launch_window, resolve_launch, validate_bindings},
    },
    model::{binding, session_trajectory},
};

#[kithara::test]
fn launch_and_lead_bounds_are_enforced() {
    let lead = CycleLimits::MAX_LEAD;
    assert_eq!(lead, 2048);
    assert_eq!(validate_bindings(&[binding(1, 0)]), Ok(()));
    assert_eq!(validate_bindings(&[binding(1, lead)]), Ok(()));
    let long = validate_bindings(&[binding(3, lead + 1)]);
    assert_eq!(long, Err(CycleReject::Lead(DestinationId::new(3))));
    assert_eq!(validate_bindings(&[]), Err(CycleReject::Unbound));
    let five = [1, 2, 3, 4, 5].map(|id| binding(id, 0));
    assert_eq!(validate_bindings(&five), Err(CycleReject::Bindings));
    let twice = [binding(1, 0), binding(1, 0)];
    let duplicate = CycleReject::DuplicateDestination(DestinationId::new(1));
    assert_eq!(validate_bindings(&twice), Err(duplicate));
    let frame = SessionFrame::new;
    let window = launch_window(frame(1000), FrameCount::new(480), lead);
    assert_eq!(window, frame(3528)..frame(i64::MAX));
    let trajectory = session_trajectory();
    let resolve = |origin, grid, window| resolve_launch(&trajectory, origin, grid, window);
    let full = || frame(0)..frame(i64::MAX);
    let grid = Some(4.0);
    let empty = frame(192_001)..frame(192_001);
    assert_eq!(resolve(8.0, grid, empty), Err(CycleReject::Window));
    let invalid = resolve(f64::NAN, grid, full());
    assert_eq!(invalid, Err(CycleReject::NonFinite));
    for refused in [0.0, -1.0, 1e-9] {
        let invalid = resolve(8.0, Some(refused), full());
        assert_eq!(invalid, Err(CycleReject::Grid));
    }
    let launch = resolve(8.0, grid, full()).expect("beat 8 is in the window");
    let point = (launch.beat, launch.frame, launch.ordinal);
    assert_eq!(point, (8.0, frame(192_000), 0));
    let later = frame(192_001)..frame(i64::MAX);
    let shifted = resolve(8.0, grid, later).expect("beat 12 follows beat 8");
    let point = (shifted.beat, shifted.frame, shifted.ordinal);
    assert_eq!(point, (12.0, frame(288_000), 1));
}
