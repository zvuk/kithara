use num_traits::ToPrimitive;

use crate::{
    atoms::design::quad::center_y,
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    render::Skin,
    shaping::{GlyphRun, TextContext},
    skin::TextRoleSkin,
};

/// A pair of clock readings, centred on the deep panel behind them.
#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(
    data = Elapsed,
    draw = self.paint(list, text, data, bounds)
)]
pub(crate) struct Clock {
    deep: Rgba,
    reading: Rgba,
    role: TextRoleSkin,
}

/// What a clock is handed each frame: where the track is, and how long it is.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Elapsed {
    pub(crate) duration: f64,
    pub(crate) position: f64,
}

impl Clock {
    pub(crate) fn new(skin: &Skin) -> Self {
        Self {
            deep: skin.rgba(skin.deck.clock_background),
            reading: skin.rgba(skin.deck.time_text.color),
            role: skin.deck.time_text,
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Elapsed,
        bounds: Rect,
    ) {
        list.fill_rect(bounds, self.deep);
        let content = format!(
            "{} / {}",
            clock_reading(data.position),
            clock_reading(data.duration)
        );
        let run = text.shape(&content, self.role, None);
        list.text(
            &run,
            &content,
            Transform::translate(centred_pt(bounds, &run)),
            self.reading,
        );
    }
}

/// Horizontal centre of `bounds` for a run of the given width.
pub(super) fn centre_x(bounds: Rect, width: f32) -> f32 {
    bounds.x + (bounds.w - width) / 2.0
}

/// Origin that centres `run` inside `bounds`.
pub(super) fn centred_pt(bounds: Rect, run: &GlyphRun) -> Pt {
    Pt {
        x: centre_x(bounds, run.width()),
        y: center_y(bounds, run),
    }
}

/// Seconds as minutes and seconds, both zero-padded so the reading keeps one
/// width as the track plays.
pub(crate) fn clock_reading(seconds: f64) -> String {
    const SECONDS_PER_MINUTE: u64 = 60;

    let total = seconds.max(0.0).floor().to_u64().unwrap_or(0);
    let minutes = total / SECONDS_PER_MINUTE;
    let seconds = total % SECONDS_PER_MINUTE;
    format!("{minutes:02}:{seconds:02}")
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Rect, centre_x, clock_reading};

    #[kithara::test]
    fn a_reading_is_zero_padded_minutes_and_seconds() {
        assert_eq!(clock_reading(0.0), "00:00");
        assert_eq!(clock_reading(61.4), "01:01");
        assert_eq!(clock_reading(3600.0), "60:00");
    }

    #[kithara::test]
    fn a_negative_reading_reads_as_the_start() {
        assert_eq!(clock_reading(-5.0), "00:00");
    }

    #[kithara::test]
    fn centre_x_places_the_run_in_the_middle_of_the_box() {
        let bounds = Rect {
            h: 10.0,
            w: 40.0,
            x: 2.0,
            y: 0.0,
        };

        assert_eq!(centre_x(bounds, 10.0), 17.0);
    }
}
