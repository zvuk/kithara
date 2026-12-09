use super::core::Cascade;
use crate::filter::FilterError;

impl Cascade {
    pub(crate) fn process_window(&mut self, samples: &mut [f32]) -> Result<(), FilterError> {
        if !samples.len().is_multiple_of(self.channels.get()) {
            return Err(FilterError::Shape);
        }
        let sections = self.sections.get();
        crate::backend::biquad_window(samples, self.channels.get(), sections, |plane, section| {
            *self
                .coefficients
                .chunks_exact(sections)
                .nth(plane)
                .expect("validated plane")
                .get(section)
                .expect("validated section")
        });
        Ok(())
    }

    pub(crate) fn copy_state_from(&mut self, source: &Self) -> Result<(), FilterError> {
        if self.channels != source.channels || self.state.len() != source.state.len() {
            return Err(FilterError::Shape);
        }
        self.state.copy_from_slice(&source.state);
        Ok(())
    }
}
