use kithara_bufpool::HasPool;
use kithara_signal::SourceSpan;
use kithara_stretch::ElasticError;

use super::{core::WarpRenderer, residency::SourceResidency};
use crate::consts;

impl<S> WarpRenderer<S>
where
    S: HasPool<f32>,
{
    pub(in crate::render) fn render_varispeed(
        &mut self,
        span: SourceSpan,
    ) -> Result<(), ElasticError> {
        let channels = usize::from(self.spec.channels());
        let frames =
            usize::try_from(span.output_frames()).map_err(|_| ElasticError::SampleCountOverflow)?;
        let samples = frames
            .checked_mul(channels)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let scratch = self.scratch.as_mut().ok_or(ElasticError::PoolCapacity)?;
        if samples > scratch.capacity() {
            return Err(ElasticError::PoolCapacity);
        }
        scratch
            .ensure_len(samples)
            .map_err(|_| ElasticError::PoolCapacity)?;
        scratch.truncate(samples);
        let resident = self.residency.as_ref().ok_or(ElasticError::PoolCapacity)?;
        render_varispeed(span, channels, resident, self.terminal_source_end, scratch)
    }
}

#[inline(never)]
fn render_varispeed(
    span: SourceSpan,
    channels: usize,
    resident: &SourceResidency,
    terminal_source_end: Option<u64>,
    scratch: &mut [f32],
) -> Result<(), ElasticError> {
    let mut steps = span
        .source_steps()
        .ok_or(ElasticError::SampleCountOverflow)?;
    if scratch.is_empty() {
        return Ok(());
    }
    let first = steps.next_step().ok_or(ElasticError::SampleCountOverflow)?;
    let mut coordinates = [first; consts::SOURCE_STEP_BLOCK_FRAMES];
    for (index, block) in scratch
        .chunks_mut(consts::SOURCE_STEP_BLOCK_FRAMES * channels)
        .enumerate()
    {
        let count = block.len() / channels;
        let start = usize::from(index == 0);
        let written = start + steps.fill(&mut coordinates[start..count]);
        for (output, step) in block
            .chunks_exact_mut(channels)
            .zip(&coordinates[..written])
        {
            let source =
                i64::try_from(step.frame).map_err(|_| ElasticError::SampleCountOverflow)?;
            super::super::source_sample::source_frame(
                resident,
                (source, step.fraction),
                step.advance,
                terminal_source_end,
                output,
            )?;
        }
        if written != count {
            return Err(ElasticError::SampleCountOverflow);
        }
    }
    Ok(())
}
