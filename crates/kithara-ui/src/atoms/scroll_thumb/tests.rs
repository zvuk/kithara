use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use super::{ThumbUse, paint};
use crate::{
    draw::{DrawCmd, DrawListBuilder, Rect, Rgba},
    interact::ScrollAxis,
};

const TRACK: Rect = Rect {
    h: 100.0,
    w: 4.0,
    x: 96.0,
    y: 0.0,
};

const COLOR: Rgba = Rgba {
    a: 1.0,
    b: 0.5,
    g: 0.5,
    r: 0.5,
};

fn drawn(usage: ThumbUse, content: f32) -> Vec<DrawCmd> {
    let mut list = DrawListBuilder::default();
    paint(
        &mut list,
        TRACK,
        ScrollAxis::Vertical,
        (content, 100.0),
        0.0,
        (4.0, COLOR, usage),
    );
    list.finish().commands().to_vec()
}

fn since(ms: u64) -> ThumbUse {
    ThumbUse {
        since_scroll: Some(Duration::from_millis(ms)),
        ..ThumbUse::default()
    }
}

#[kithara::test]
fn scroll_thumb_is_hidden_with_the_pointer_away_and_no_recent_scroll() {
    assert!(drawn(ThumbUse::default(), 400.0).is_empty());
    assert!(drawn(since(2_000), 400.0).is_empty());
}

#[kithara::test]
fn scroll_thumb_shows_with_the_pointer_inside() {
    let usage = ThumbUse {
        over: true,
        ..ThumbUse::default()
    };
    assert_eq!(drawn(usage, 400.0).len(), 1);
}

#[kithara::test]
fn scroll_thumb_shows_for_800ms_after_an_offset_change_then_fades() {
    assert_eq!(drawn(since(800), 400.0).len(), 1);
    assert!(since(875).opacity() > 0.0 && since(875).opacity() < 1.0);
    assert!(drawn(since(950), 400.0).is_empty());
}

#[kithara::test]
fn scroll_thumb_shows_while_held_even_with_the_pointer_away() {
    let usage = ThumbUse {
        held: true,
        ..ThumbUse::default()
    };
    assert_eq!(drawn(usage, 400.0).len(), 1);
}

#[kithara::test]
fn scroll_thumb_is_absent_when_the_rows_fit_even_under_the_pointer() {
    let usage = ThumbUse {
        over: true,
        held: true,
        since_scroll: Some(Duration::ZERO),
    };
    assert!(drawn(usage, 100.0).is_empty());
}

#[kithara::test]
fn scroll_thumb_draws_no_rail_in_any_state() {
    for usage in [
        ThumbUse::default(),
        since(100),
        ThumbUse {
            over: true,
            ..ThumbUse::default()
        },
    ] {
        assert!(drawn(usage, 400.0).len() <= 1);
    }
}
