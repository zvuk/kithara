use kithara_bufpool::{HasPool, PoolRegion};
use kithara_dsp::spectrum::{Fft, FftLen, HopFraction, SpectralSustain};

use crate::{SamplerError, consts};

#[derive(Default)]
pub(crate) struct DronePool {
    slots: Vec<Vec<SpectralSustain>>,
}

impl DronePool {
    pub(crate) fn try_new<S: HasPool<f32>>(
        capacity: usize,
        max_channels: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, SamplerError> {
        let mut slots: Vec<Vec<SpectralSustain>> = Vec::new();
        for _ in 0..capacity {
            let mut channels: Vec<SpectralSustain> = Vec::new();
            for _ in 0..max_channels {
                let fft = Fft::new(FftLen::new(consts::DRONE_WINDOW_FRAMES)?)?;
                channels.push(SpectralSustain::new(fft, HopFraction::Half, 1, pools)?);
            }
            slots.push(channels);
        }
        Ok(Self { slots })
    }

    pub(crate) fn reset(&mut self, slot: usize) {
        for kernel in &mut self.slots[slot] {
            kernel.reset();
        }
    }

    pub(crate) fn sample_frame<F>(
        &mut self,
        slot: usize,
        source_channels: usize,
        mut read: F,
    ) -> [f32; consts::MAX_CHANNELS]
    where
        F: FnMut(usize, &mut [f32]),
    {
        let mut frame = [0.0; consts::MAX_CHANNELS];
        for (channel, kernel) in self.slots[slot]
            .iter_mut()
            .enumerate()
            .take(source_channels)
        {
            kernel
                .process_with(std::slice::from_mut(&mut frame[channel]), |_, window| {
                    read(channel, window);
                })
                .expect("invariant: spectral buffers keep their construction shape");
        }
        std::array::from_fn(|channel| frame[channel % source_channels])
    }
}
