use std::ops::Range;

use kithara_command::LevelInbox;
use kithara_effects::eq::GainShapeError;
use kithara_signal::SessionFrame;

use super::super::processor::Deck;
use crate::{bridge::DeckProtocol, rt::FxSlotStore};

impl Deck {
    /// Finish the range under the prepared deck controls.
    ///
    /// An FX transition can keep an otherwise idle deck rendering. Snap trim
    /// and output to their targets as on an idle range, so the first sourced
    /// frame uses the same gain in any block partition.
    pub(in crate::rt) fn finish_range(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        (start, range): (SessionFrame, Range<usize>),
        ([left, right], sends): ([&mut [f32]; 2], &mut [&mut [f32]]),
        (sourced, fx_slots): (bool, Option<(&FxSlotStore, bool)>),
    ) -> Result<bool, GainShapeError> {
        let at = SessionFrame::new(
            i64::from(start).saturating_add(i64::try_from(range.start).unwrap_or(i64::MAX)),
        );
        self.programs.write(level, at, range.len());
        if let Some((store, true)) = fx_slots {
            self.render
                .sync_fx_slots(store, &self.programs, range.start);
        }
        let programs = self.programs.any_applied().then_some(&self.programs);
        let tail = !sourced && self.render.has_tail();
        let sounded = sourced || tail || self.render.route_transition(programs, range.len());
        if sounded {
            if !sourced && !tail {
                self.render.idle();
            }
            self.render.run(left, right, programs)?;
            self.render
                .send_fx([left, right], sends, range.clone(), programs);
        } else {
            self.render.advance(range.len(), &self.programs)?;
            self.render.idle();
        }
        if let Some(last) = range.end.checked_sub(1) {
            self.finish_programs(
                level,
                SessionFrame::new(
                    i64::from(start).saturating_add(i64::try_from(last).unwrap_or(i64::MAX)),
                ),
            );
        }
        Ok(sounded)
    }
}
