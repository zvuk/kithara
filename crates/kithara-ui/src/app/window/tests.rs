use std::path::PathBuf;

use kithara_platform::time::{Duration, Instant, WallInstant};
use kithara_test_utils::kithara;
use wgpu_vello::SurfaceError;
use winit::{
    dpi::PhysicalPosition,
    event::{ElementState, MouseButton},
};

use super::runner::{
    Clicks, FrameClock, SurfaceRecovery, mouse_event, scale_pointer, surface_recovery, wake_at,
};
use crate::{
    draw::Pt,
    interact::{PointerButton, PointerPhase},
    render::{OsFileEvent, UiEvent},
};

#[kithara::test]
fn the_window_forwards_both_edges_of_non_primary_presses() {
    for (state, phase) in [
        (ElementState::Pressed, PointerPhase::Down),
        (ElementState::Released, PointerPhase::Up),
    ] {
        assert_eq!(
            mouse_event(state, MouseButton::Right),
            (phase, PointerButton::Secondary)
        );
        assert_eq!(
            mouse_event(state, MouseButton::Other(6)),
            (phase, PointerButton::Other(6))
        );
    }
}

#[kithara::test]
fn the_frame_clock_reports_the_gap_between_two_wakes() {
    let start = WallInstant::now();
    let mut frames = FrameClock::new(start);

    assert_eq!(
        frames.step(start + Duration::from_millis(16)),
        Duration::from_millis(16)
    );
    assert_eq!(
        frames.step(start + Duration::from_millis(516)),
        Duration::from_millis(500)
    );
}

#[kithara::test]
fn idle_has_no_wake_and_delays_use_the_earliest_deadline() {
    let start = WallInstant::now();
    let at = Duration::from_millis;
    assert_eq!(wake_at(start, at(10), None, None), None);
    let wake = wake_at(start, at(10), Some(at(50)), Some(at(30)));
    assert_eq!(wake, Some(start + at(20)));
    assert_eq!(wake_at(start, at(10), Some(at(5)), None), Some(start));
}

#[kithara::test]
fn two_quick_presses_in_the_same_place_are_one_double_click() {
    let mut clicks = Clicks::default();
    let start = Instant::now();
    let at = PhysicalPosition::new(100.0, 100.0);

    assert_eq!(clicks.press(at, start), 1);
    assert_eq!(clicks.press(at, start + Duration::from_millis(120)), 2);
    assert_eq!(clicks.press(at, start + Duration::from_millis(240)), 3);
}

#[kithara::test]
fn a_pause_or_a_move_starts_the_count_again() {
    let mut clicks = Clicks::default();
    let start = Instant::now();
    let at = PhysicalPosition::new(100.0, 100.0);

    assert_eq!(clicks.press(at, start), 1);
    assert_eq!(
        clicks.press(at, start + Duration::from_millis(900)),
        1,
        "a press long after the last one starts a new run"
    );
    assert_eq!(
        clicks.press(
            PhysicalPosition::new(140.0, 100.0),
            start + Duration::from_millis(950)
        ),
        1,
        "a press away from the last one starts a new run"
    );
}

#[kithara::test]
fn retries_only_recoverable_surface_errors() {
    assert_eq!(
        surface_recovery(&SurfaceError::Timeout),
        SurfaceRecovery::Retry
    );
    assert_eq!(
        surface_recovery(&SurfaceError::Outdated),
        SurfaceRecovery::Reconfigure
    );
    assert_eq!(
        surface_recovery(&SurfaceError::Lost),
        SurfaceRecovery::Reconfigure
    );
    assert_eq!(
        surface_recovery(&SurfaceError::OutOfMemory),
        SurfaceRecovery::Stop
    );
    assert_eq!(
        surface_recovery(&SurfaceError::Other),
        SurfaceRecovery::Stop
    );
}

#[kithara::test]
fn an_unknown_pointer_has_no_logical_position() {
    assert_eq!(
        scale_pointer(PhysicalPosition::new(40.0, 20.0), 2.0, false),
        None
    );
}

#[kithara::test]
fn a_known_pointer_is_scaled_into_logical_points() {
    assert_eq!(
        scale_pointer(PhysicalPosition::new(40.0, 20.0), 2.0, true),
        Some(Pt { x: 20.0, y: 10.0 })
    );
    assert_eq!(
        scale_pointer(PhysicalPosition::new(240.0, 120.0), 2.0, true),
        Some(Pt { x: 120.0, y: 60.0 })
    );
    assert_eq!(
        scale_pointer(PhysicalPosition::new(100.0, 50.0), 0.0, true),
        None
    );
    for (x, y) in [
        (f64::NAN, 1.0),
        (1.0, f64::INFINITY),
        (f64::NEG_INFINITY, 1.0),
        (1.0e300, 1.0),
        (1.0, -1.0e300),
    ] {
        assert_eq!(
            scale_pointer(PhysicalPosition::new(x, y), 2.0, true),
            None,
            "({x}, {y})"
        );
    }
}

#[kithara::test]
fn file_drag_events_carry_the_logical_pointer() {
    let path = PathBuf::from("/library/track.wav");
    let at = scale_pointer(PhysicalPosition::new(24.0, 16.0), 2.0, true);
    let missed = scale_pointer(PhysicalPosition::new(24.0, 16.0), 2.0, false);

    assert_eq!(at, Some(Pt { x: 12.0, y: 8.0 }));
    assert_eq!(missed, None);
    assert_eq!(
        OsFileEvent::Hovered {
            path: path.clone(),
            at,
        },
        OsFileEvent::Hovered {
            path: path.clone(),
            at: Some(Pt { x: 12.0, y: 8.0 }),
        }
    );
    assert_eq!(
        OsFileEvent::Dropped {
            path: path.clone(),
            at: missed,
        },
        OsFileEvent::Dropped { path, at: None }
    );
    assert_ne!(
        UiEvent::OsFile(OsFileEvent::HoverLeft),
        UiEvent::OsFile(OsFileEvent::Hovered {
            path: PathBuf::from("/library/track.wav"),
            at: Some(Pt { x: 12.0, y: 8.0 }),
        })
    );
}
