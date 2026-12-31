use num_traits::{ToPrimitive, cast::AsPrimitive};

use crate::render::ReadValue;

/// A mode and an amount as their owners report them. A value outside its
/// domain is not there.
#[derive(Clone, PartialEq)]
pub(crate) struct RouteData {
    pub(crate) items: Vec<String>,
    pub(crate) amount: Option<f32>,
    pub(crate) mode: Option<usize>,
    /// The mode that keeps the amount as it stands.
    pub(crate) off: Option<usize>,
    pub(crate) disabled: bool,
}

impl RouteData {
    pub(crate) fn code(&self) -> Option<&str> {
        self.items.get(self.mode?).map(String::as_str)
    }

    /// Whether the amount cannot change.
    pub(crate) fn idle(&self) -> bool {
        self.disabled || self.mode.is_none() || self.mode == self.off
    }

    pub(crate) fn percent(&self) -> Option<String> {
        const PERCENT: f32 = 100.0;

        self.amount
            .map(|amount| format!("{}", (amount * PERCENT).round()))
    }
}

/// The amount an owner reports.
pub(crate) fn amount_of(value: f64) -> Option<f32> {
    (0.0..=1.0).contains(&value).then(|| value.as_())
}

/// The mode an owner reports: the index of one of these many.
pub(crate) fn mode_of(value: Option<&ReadValue<'_>>, count: usize) -> Option<usize> {
    let Some(ReadValue::Scalar(value)) = value else {
        return None;
    };
    (value.fract() == 0.0)
        .then(|| value.to_usize())?
        .filter(|index| *index < count)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::atoms::route::{DualRingKnob, RouteBar};

    #[kithara::test]
    #[case::first(0.0, Some(0))]
    #[case::last(2.0, Some(2))]
    #[case::past_the_last(3.0, None)]
    #[case::negative(-1.0, None)]
    #[case::between(1.5, None)]
    #[case::unknown(f64::NAN, None)]
    #[case::endless(f64::INFINITY, None)]
    fn a_mode_is_the_index_of_an_item(#[case] value: f64, #[case] mode: Option<usize>) {
        assert_eq!(mode_of(Some(&ReadValue::Scalar(value)), 3), mode);
    }

    #[kithara::test]
    #[case::none(0.0, Some(0.0))]
    #[case::all(1.0, Some(1.0))]
    #[case::negative(-0.01, None)]
    #[case::too_much(1.01, None)]
    #[case::unknown(f64::NAN, None)]
    fn an_amount_is_a_share(#[case] value: f64, #[case] amount: Option<f32>) {
        assert_eq!(amount_of(value), amount);
    }

    use crate::{
        builtin,
        draw::{DrawCmd, DrawListBuilder, Geom, Paint, Rect},
        shaping::TextContext,
    };

    fn route(mode: usize) -> RouteData {
        RouteData {
            items: ["OFF", "SND", "INS"].map(str::to_owned).into(),
            mode: Some(mode),
            off: Some(0),
            amount: Some(0.88),
            disabled: false,
        }
    }

    #[kithara::test]
    fn step_marks_the_selected_disc_and_shows_the_stored_amount_in_off() {
        let skin = builtin::skin();
        let mut text = TextContext::new().unwrap();
        for (step, mode) in [(true, 1), (false, 0)] {
            let mut list = DrawListBuilder::default();
            let bounds = Rect {
                x: 0.0,
                y: 0.0,
                w: 42.0,
                h: if step { 48.0 } else { 42.0 },
            };
            DualRingKnob::new(step, skin).paint(&mut list, &mut text, &route(mode), bounds);
            let list = list.finish();
            let mut marks = Vec::new();
            let mut words: Vec<&str> = Vec::new();
            let mut arcs = 0;
            let mut disc = None;
            for cmd in list.commands() {
                match cmd {
                    DrawCmd::Fill {
                        geom: Geom::Rect(rect),
                        paint: Paint::Solid(color),
                    } => marks.push((rect, *color)),
                    DrawCmd::Fill {
                        geom: Geom::Circle { radius, .. },
                        ..
                    } => disc = Some(*radius),
                    DrawCmd::Stroke {
                        geom: Geom::Arc { .. },
                        ..
                    } => arcs += 1,
                    DrawCmd::Text { content, .. } => words.push(content),
                    _ => {}
                }
            }
            assert_eq!(disc, Some(18.0 * 0.62));
            assert_eq!(arcs, if step { 2 } else { 1 });
            assert_eq!(words, [if step { "SND" } else { "OFF" }, "88"]);
            assert_eq!(marks.len(), if step { 3 } else { 0 });
            if step {
                assert_eq!(marks[1].1, skin.rgba(skin.dual_ring_knob.mark_on_color));
                assert_eq!(
                    (marks[1].0.w, marks[1].0.h, marks[1].0.x - marks[0].0.x),
                    (4.0, 4.0, 7.0)
                );
            }
        }
    }

    #[kithara::test]
    fn bar_splits_the_readout_at_the_fill_edge_and_paints_each_mode() {
        let mut list = DrawListBuilder::default();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 132.0,
            h: 16.0,
        };
        let skin = builtin::skin();
        RouteBar::new(skin).paint(
            &mut list,
            &mut TextContext::new().unwrap(),
            &route(2),
            bounds,
        );
        let list = list.finish();
        let mut modes: Vec<&str> = Vec::new();
        let mut parts = Vec::new();
        for command in list.commands() {
            match command {
                DrawCmd::Text { content, .. } => modes.push(content),
                DrawCmd::Clip { region, list } => {
                    let [DrawCmd::Text { content, color, .. }] = list.commands() else {
                        panic!("one amount per clip")
                    };
                    assert_eq!(&**content, "88");
                    parts.push((region, *color));
                }
                _ => {}
            }
        }
        assert_eq!(modes, ["OFF", "SND", "INS"]);
        assert_eq!(parts.len(), 2);
        let (filled, empty) = (parts[0], parts[1]);
        assert_eq!(filled.0.x + filled.0.w, empty.0.x);
        assert!((filled.0.w / (filled.0.w + empty.0.w) - 0.88).abs() < 1e-5);
        assert_ne!(filled.1, empty.1);
    }
}
