use super::{output::OutputCursor, stream::StreamCore};
use crate::{ElasticDrain, ElasticError};

impl StreamCore {
    fn advance_tail_grain(&mut self) -> Result<(), ElasticError> {
        if self.anchor.is_some() {
            self.schedule_anchored(true)?;
        } else {
            if !self.request_pending {
                self.native.next(&mut self.request);
                self.input.set_requested(self.native.specify(&self.request));
                self.request_pending = true;
            }
            self.synthesise(true, true)?;
        }
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.anchor = None;
        self.cue_grain_pending = false;
        self.input.clear();
        self.output_cursor = None;
        self.request.position = f64::NAN;
        self.request.speed = 1.0;
        self.request.reset = 0;
        self.request_pending = false;
        self.samples_needed = 0.0;
        self.unprimed_started = false;
    }

    fn consume_tail(
        &mut self,
        source_end: f64,
        output: &mut [f32],
        capacity: usize,
        drained: usize,
    ) -> Result<usize, ElasticError> {
        let Some(cursor) = &mut self.output_cursor else {
            return Ok(0);
        };
        if let Some(anchor) = self.anchor {
            cursor.discard_before(anchor)?;
        }
        cursor.consume_to_end(
            &self.output,
            source_end,
            capacity.saturating_sub(drained),
            Some(output),
            drained,
        )
    }

    pub(super) fn discard(&mut self) -> Result<(), ElasticError> {
        if self.request_pending {
            self.synthesise(true, true)?;
        }
        self.flush_invalid()?;
        self.clear();
        Ok(())
    }

    fn finish_pending_invalid(&mut self) -> Result<(), ElasticError> {
        if !self.request_pending {
            return Ok(());
        }
        self.input.analyse(&mut self.native, false, true)?;
        self.request_pending = false;
        let output_stride = self.output.stride().get();
        self.native
            .synthesise(self.output.as_samples_mut(), output_stride)?;
        Ok(())
    }

    pub(super) fn flush_invalid(&mut self) -> Result<(), ElasticError> {
        for _ in 0..Self::PIPELINE_GRAINS {
            if self.native.is_flushed() {
                return Ok(());
            }
            self.request.position = f64::NAN;
            self.request.reset = 0;
            self.input.set_requested(self.native.specify(&self.request));
            self.request_pending = true;
            self.synthesise(false, true)?;
        }
        if self.native.is_flushed() {
            Ok(())
        } else {
            Err(ElasticError::EnginePreparation(
                "Bungee did not flush within its four-grain pipeline",
            ))
        }
    }

    pub(super) fn output_position(&self) -> Option<f64> {
        self.output_cursor.as_ref().and_then(OutputCursor::position)
    }

    pub(super) fn recover(&mut self) -> Result<(), ElasticError> {
        let result = self
            .finish_pending_invalid()
            .and_then(|()| self.flush_invalid());
        self.clear();
        result
    }

    pub(super) fn source_end(&self) -> i32 {
        self.input.end()
    }

    pub(super) fn terminal_tail(
        &mut self,
        output: &mut [f32],
        capacity: usize,
    ) -> Result<ElasticDrain, ElasticError> {
        let source_end = f64::from(self.input.end());
        let mut drained = 0usize;
        let mut stalled = 0usize;
        for grain in 0..=Self::TERMINAL_GRAIN_LIMIT {
            let consumed = self.consume_tail(source_end, output, capacity, drained)?;
            drained = drained
                .checked_add(consumed)
                .ok_or(ElasticError::SampleCountOverflow)?;
            if self
                .output_position()
                .is_some_and(|position| position >= source_end)
            {
                self.discard()?;
                return Ok(ElasticDrain::new(drained, true));
            }
            if drained == capacity {
                return Ok(ElasticDrain::new(drained, false));
            }
            if grain == Self::TERMINAL_GRAIN_LIMIT {
                break;
            }
            let previous_end = self
                .output_cursor
                .as_ref()
                .and_then(OutputCursor::end_position);
            self.advance_tail_grain()?;
            if self
                .output_cursor
                .as_ref()
                .is_some_and(|cursor| cursor.advances(previous_end))
            {
                stalled = 0;
            } else {
                stalled += 1;
            }
            if stalled > Self::PIPELINE_GRAINS {
                return Err(ElasticError::EnginePreparation(
                    "Bungee terminal output stopped advancing",
                ));
            }
        }
        if drained > 0 {
            Ok(ElasticDrain::new(drained, false))
        } else {
            Err(ElasticError::EnginePreparation(
                "Bungee terminal output exceeded its fixed grain bound",
            ))
        }
    }
}
