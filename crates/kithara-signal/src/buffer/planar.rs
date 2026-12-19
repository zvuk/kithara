use std::ops::Range;

use kithara_bufpool::{HasPool, PoolRegion, PooledVec, SampleBuffer, VecKey};
use kithara_sample::{Sample, SamplePolicy, SampleRepr, SampleSlice, SampleSliceMut};

use super::storage::PlaneStorage;
use crate::{AudioSpec, FrameCount, SignalError};

/// Pool-backed channel-major samples with independent logical length and stride.
#[derive(Debug)]
#[non_exhaustive]
pub struct PlanarStorage<B: PlaneStorage> {
    spec: AudioSpec,
    frames: FrameCount,
    stride: FrameCount,
    start: usize,
    samples: B,
}

/// Raw numerical float storage for existing callers.
pub type PlanarBuffer = PlanarStorage<SampleBuffer>;

/// Pool-backed PCM with a fixed representation and policy.
///
/// ```compile_fail
/// use kithara_signal::Planar;
/// fn escape(buffer: &mut Planar<f32>) {
///     let _: &mut [f32] = buffer.as_samples_mut();
/// }
/// ```
pub type Planar<T, P = <T as SampleRepr>::DefaultPolicy, const N: usize = 8> =
    PlanarStorage<PooledVec<Sample<T, P>, N>>;

/// Borrowed PCM planes with their original channel stride.
pub type PlanarRef<'a, T, P = <T as SampleRepr>::DefaultPolicy> = PlanarView<'a, Sample<T, P>>;

impl PlanarBuffer {
    /// Get raw numerical storage from the caller's region.
    /// # Errors
    /// Returns an error for invalid shape or exhausted capacity.
    pub fn new<S: HasPool<f32>>(
        pools: &PoolRegion<S>,
        spec: AudioSpec,
        frames: FrameCount,
    ) -> Result<Self, SignalError> {
        Self::from_storage(pools.get::<f32>(), spec, frames)
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>, const N: usize> Planar<T, P, N>
where
    Sample<T, P>: Send,
{
    /// Get typed PCM storage from the caller's region.
    /// # Errors
    /// Returns an error for invalid shape, policy, or exhausted capacity.
    pub fn new<S: HasPool<VecKey<Sample<T, P>, N>>>(
        pools: &PoolRegion<S>,
        spec: AudioSpec,
        frames: FrameCount,
    ) -> Result<Self, SignalError> {
        Self::from_storage(pools.get::<VecKey<Sample<T, P>, N>>(), spec, frames)
    }
}

impl<B: PlaneStorage> PlanarStorage<B> {
    fn from_storage(samples: B, spec: AudioSpec, frames: FrameCount) -> Result<Self, SignalError> {
        spec.sample_count(frames)?;
        B::silence()?;
        let mut buffer = Self {
            spec,
            frames: FrameCount::new(0),
            stride: FrameCount::new(0),
            start: 0,
            samples,
        };
        buffer.resize_frames(frames)?;
        Ok(buffer)
    }

    /// Complete channel-major storage, including reserved stride.
    #[must_use]
    pub fn as_samples(&self) -> &[B::Element] {
        &self.samples
    }

    /// Complete channel-major storage, including reserved stride.
    #[must_use]
    pub fn as_samples_mut(&mut self) -> &mut [B::Element] {
        &mut self.samples
    }

    /// Borrow one logical channel.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when `channel` is out of range.
    pub fn channel(&self, channel: usize) -> Result<&[B::Element], SignalError> {
        self.view().channel(channel)
    }

    /// Mutably borrow one logical channel.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when `channel` is out of range.
    pub fn channel_mut(&mut self, channel: usize) -> Result<&mut [B::Element], SignalError> {
        let range = channel_range(
            channel,
            self.spec.channel_count()?.get(),
            self.stride.get(),
            self.start,
            self.frames.get(),
        )?;
        Ok(&mut self.samples[range])
    }

    /// Reset the logical queue while retaining pooled storage and stride.
    pub const fn clear(&mut self) {
        self.frames = FrameCount::new(0);
        self.start = 0;
    }

    /// Extend the logical frame count and return the appended range.
    /// Set new PCM samples to the equilibrium value.
    /// Raw numerical storage keeps initialized spare values.
    ///
    /// # Errors
    ///
    /// Returns a signal error for size overflow or pool exhaustion.
    pub fn extend_frames(&mut self, frames: FrameCount) -> Result<Range<usize>, SignalError> {
        let start = self.frames.get();
        let channels = self.spec.channel_count()?.get();
        let end =
            start
                .checked_add(frames.get())
                .ok_or_else(|| SignalError::SampleCountOverflow {
                    channels,
                    frames: frames.get(),
                })?;
        let silence = B::silence()?;
        self.reserve_frames(FrameCount::new(end))?;
        self.samples.expose(
            channels,
            self.stride.get(),
            self.start + start..self.start + end,
            silence,
        );
        self.frames = FrameCount::new(end);
        Ok(start..end)
    }

    #[must_use]
    pub const fn frames(&self) -> FrameCount {
        self.frames
    }

    fn reserve_frames(&mut self, frames: FrameCount) -> Result<(), SignalError> {
        let silence = B::silence()?;
        if frames.get() <= self.stride.get().saturating_sub(self.start) {
            return Ok(());
        }
        let channels = self.spec.channel_count()?.get();
        let requested = self.spec.sample_count(frames)?.get();
        self.samples
            .grow(requested, silence)
            .map_err(|_| SignalError::PoolCapacity {
                required_samples: requested,
            })?;
        // Use only capacity already charged by the owner. Never request speculative growth.
        let available = self.samples.capacity() / channels;
        let stride = self
            .stride
            .get()
            .saturating_mul(2)
            .max(frames.get())
            .min(available);
        self.samples
            .grow(channels * stride, silence)
            .map_err(|_| SignalError::PoolCapacity {
                required_samples: channels * stride,
            })?;
        let old_stride = self.stride.get();
        let logical = self.frames.get();
        if stride == old_stride {
            for channel in 0..channels {
                let base = channel * old_stride;
                self.samples
                    .copy_within(base + self.start..base + self.start + logical, base);
                self.samples[base + logical..base + stride].fill(silence);
            }
        } else {
            for channel in (0..channels).rev() {
                let from = channel * old_stride + self.start;
                let to = channel * stride;
                self.samples.copy_within(from..from + logical, to);
                self.samples[to + logical..to + stride].fill(silence);
            }
        }
        self.start = 0;
        self.stride = FrameCount::new(stride);
        Ok(())
    }

    /// Change the logical frame count, growing pooled storage when necessary.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when the requested storage cannot be represented or reserved.
    pub fn resize_frames(&mut self, frames: FrameCount) -> Result<(), SignalError> {
        let silence = B::silence()?;
        self.reserve_frames(frames)?;
        if frames > self.frames {
            let channels = self.spec.channel_count()?.get();
            let old_frames = self.frames.get();
            for channel in 0..channels {
                let start = channel * self.stride.get() + self.start + old_frames;
                let end = channel * self.stride.get() + self.start + frames.get();
                self.samples[start..end].fill(silence);
            }
        }
        self.frames = frames;
        Ok(())
    }

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }

    /// Per-channel storage stride, including reserved frames beyond the logical end.
    #[must_use]
    pub const fn stride(&self) -> FrameCount {
        self.stride
    }

    /// Remove frames from the front of every channel without reallocating.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when `frames` exceeds the logical frame count.
    pub fn truncate_front(&mut self, frames: FrameCount) -> Result<(), SignalError> {
        let remove = frames.get();
        let logical = self.frames.get();
        if remove > logical {
            return Err(SignalError::FrameRange {
                start: 0,
                end: remove,
                frames: logical,
            });
        }

        let retained = logical - remove;
        if B::ACTIVE_RANGE {
            self.start += remove;
        } else {
            let silence = B::silence()?;
            for channel in 0..self.spec.channel_count()?.get() {
                let base = channel * self.stride.get();
                self.samples
                    .copy_within(base + remove..base + logical, base);
                self.samples[base + retained..base + logical].fill(silence);
            }
        }
        self.frames = FrameCount::new(retained);
        Ok(())
    }

    #[must_use]
    pub fn view(&self) -> PlanarView<'_, B::Element> {
        PlanarView {
            frames: self.frames,
            samples: &self.samples,
            spec: self.spec,
            start: self.start,
            stride: self.stride,
        }
    }
}

impl PlanarBuffer {
    /// Compact channel stride and release pooled capacity beyond the logical frames.
    /// This can reallocate and must run outside real-time rendering.
    pub fn shrink_to_fit(&mut self) {
        let frames = self.frames.get();
        let channels = usize::from(self.spec.channels());
        if self.stride != self.frames || self.start != 0 {
            for channel in 0..channels {
                let start = channel * self.stride.get() + self.start;
                self.samples
                    .copy_within(start..start + frames, channel * frames);
            }
            self.start = 0;
            self.stride = self.frames;
        }
        self.samples.truncate(channels * frames);
        self.samples.shrink_to_fit();
    }
}

/// Borrowed channel-major samples.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct PlanarView<'a, E = f32> {
    samples: &'a [E],
    spec: AudioSpec,
    frames: FrameCount,
    stride: FrameCount,
    start: usize,
}

impl<'a, E> PlanarView<'a, E> {
    /// Borrow one channel from this view.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when `channel` is out of range.
    pub fn channel(&self, channel: usize) -> Result<&'a [E], SignalError> {
        let range = channel_range(
            channel,
            self.spec.channel_count()?.get(),
            self.stride.get(),
            self.start,
            self.frames.get(),
        )?;
        Ok(&self.samples[range])
    }

    /// Borrow each logical channel, including empty channels, in channel order.
    pub fn channels(self) -> impl ExactSizeIterator<Item = &'a [E]> {
        (0..usize::from(self.spec.channels())).map(move |channel| {
            let start = channel * self.stride.get() + self.start;
            &self.samples[start..start + self.frames.get()]
        })
    }

    #[must_use]
    pub const fn frames(&self) -> FrameCount {
        self.frames
    }

    /// Select a relative frame range without allocating channel metadata.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when `range` exceeds this view.
    pub fn range(self, range: Range<usize>) -> Result<Self, SignalError> {
        let (start, frames) = subrange(self.start, self.frames.get(), range)?;
        Ok(Self {
            frames,
            start,
            samples: self.samples,
            spec: self.spec,
            stride: self.stride,
        })
    }

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }

    #[must_use]
    pub const fn stride(&self) -> FrameCount {
        self.stride
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>, const N: usize> Planar<T, P, N> {
    /// Borrow one admitted channel without scanning elements.
    /// # Errors
    /// Returns an error for an invalid channel or policy.
    pub fn channel_samples(&self, channel: usize) -> Result<SampleSlice<'_, T, P>, SignalError> {
        SampleSlice::try_from_samples(self.channel(channel)?).map_err(SignalError::Samples)
    }

    /// Mutably borrow one admitted channel without raw mutable access.
    /// # Errors
    /// Returns an error for an invalid channel or policy.
    pub fn channel_samples_mut(
        &mut self,
        channel: usize,
    ) -> Result<SampleSliceMut<'_, T, P>, SignalError> {
        SampleSliceMut::try_from_samples_mut(self.channel_mut(channel)?)
            .map_err(SignalError::Samples)
    }
}

impl<'a, T: SampleRepr, P: SamplePolicy<T>> PlanarRef<'a, T, P> {
    /// Borrow one admitted channel without scanning elements.
    /// # Errors
    /// Returns an error for an invalid channel or policy.
    pub fn channel_samples(&self, channel: usize) -> Result<SampleSlice<'a, T, P>, SignalError> {
        SampleSlice::try_from_samples(self.channel(channel)?).map_err(SignalError::Samples)
    }
}

fn channel_range(
    channel: usize,
    channels: usize,
    stride: usize,
    start: usize,
    frames: usize,
) -> Result<Range<usize>, SignalError> {
    if channel >= channels {
        return Err(SignalError::ChannelRange { channel, channels });
    }
    let begin = channel
        .checked_mul(stride)
        .and_then(|base| base.checked_add(start))
        .ok_or(SignalError::SampleCountOverflow {
            channels,
            frames: stride,
        })?;
    let end = begin
        .checked_add(frames)
        .ok_or(SignalError::SampleCountOverflow { frames, channels })?;
    Ok(begin..end)
}

fn subrange(
    base: usize,
    available: usize,
    range: Range<usize>,
) -> Result<(usize, FrameCount), SignalError> {
    if range.start > range.end || range.end > available {
        return Err(SignalError::FrameRange {
            start: range.start,
            end: range.end,
            frames: available,
        });
    }
    let start = base
        .checked_add(range.start)
        .ok_or(SignalError::FrameRange {
            start: range.start,
            end: range.end,
            frames: available,
        })?;
    Ok((start, FrameCount::new(range.end - range.start)))
}

#[cfg(test)]
mod tests {

    use kithara_core_test_fixtures::{negative_pcm_ramp, pcm_ramp};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{consts, test_pools::pools_with_budget};

    fn stereo() -> AudioSpec {
        AudioSpec::stereo(consts::INTERLEAVED_RATE)
    }

    #[kithara::test]
    fn reserve_resize_and_front_truncation_preserve_channel_major_data() {
        let pcm_ramp = pcm_ramp();
        let pools = pools_with_budget(128 * size_of::<f32>());
        let mut planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(3))
            .expect("initial planar storage fits");
        planar
            .channel_mut(0)
            .expect("left channel exists")
            .copy_from_slice(&pcm_ramp[..3]);
        planar
            .channel_mut(1)
            .expect("right channel exists")
            .copy_from_slice(&pcm_ramp[3..6]);

        planar
            .reserve_frames(FrameCount::new(8))
            .expect("stride growth fits");
        assert_eq!(planar.stride(), FrameCount::new(8));
        assert_eq!(
            planar.channel(0).expect("left channel exists"),
            [1.0, 2.0, 3.0]
        );
        assert_eq!(
            planar.channel(1).expect("right channel exists"),
            [4.0, 5.0, 6.0]
        );

        planar
            .resize_frames(FrameCount::new(5))
            .expect("logical growth stays reserved");
        assert_eq!(
            planar.channel(0).expect("left channel exists"),
            [1.0, 2.0, 3.0, 0.0, 0.0]
        );
        planar
            .truncate_front(FrameCount::new(2))
            .expect("front range exists");
        assert_eq!(
            planar.channel(0).expect("left channel exists"),
            [3.0, 0.0, 0.0]
        );
        assert_eq!(
            planar.channel(1).expect("right channel exists"),
            [6.0, 0.0, 0.0]
        );
    }

    #[kithara::test]
    fn incremental_resize_grows_stride_geometrically() {
        let pcm_ramp = pcm_ramp();
        let negative_pcm_ramp = negative_pcm_ramp();
        let pools = pools_with_budget(1_024 * size_of::<f32>());
        let mut planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(0))
            .expect("empty planar storage is valid");
        let mut growths = 0;
        let mut previous_stride = planar.stride();

        for frames in 1..=129 {
            planar
                .resize_frames(FrameCount::new(frames))
                .expect("incremental growth fits");
            if planar.stride() != previous_stride {
                growths += 1;
                previous_stride = planar.stride();
            }
            let value = pcm_ramp[frames - 1];
            planar.channel_mut(0).expect("left channel exists")[frames - 1] = value;
            planar.channel_mut(1).expect("right channel exists")[frames - 1] =
                negative_pcm_ramp[frames - 1];
        }

        assert!(growths <= 9, "129 appends required {growths} stride moves");
        for frame in 1..=129 {
            let value = f32::from(u16::try_from(frame).expect("fixture frame fits u16"));
            assert_eq!(
                planar.channel(0).expect("left channel exists")[frame - 1],
                value
            );
            assert_eq!(
                planar.channel(1).expect("right channel exists")[frame - 1],
                -value
            );
        }
    }

    #[kithara::test]
    fn exact_budget_growth_is_not_rejected_by_amortization() {
        let exact_samples = 18;
        let pools = pools_with_budget(exact_samples * size_of::<f32>());
        let mut planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(8))
            .expect("initial planar storage fits");

        planar
            .resize_frames(FrameCount::new(9))
            .expect("exact requested shape fits the region budget");

        assert_eq!(planar.frames(), FrameCount::new(9));
        assert_eq!(planar.stride(), FrameCount::new(9));
    }

    #[kithara::test]
    fn view_ranges_and_channels_are_checked() {
        let pools = pools_with_budget(64 * size_of::<f32>());
        let planar =
            PlanarBuffer::new(&pools, stereo(), FrameCount::new(3)).expect("planar storage fits");

        assert_eq!(
            planar.view().range(2..4).map(|view| view.frames()),
            Err(SignalError::FrameRange {
                start: 2,
                end: 4,
                frames: 3,
            })
        );
        assert_eq!(
            planar.channel(2).map(<[f32]>::len),
            Err(SignalError::ChannelRange {
                channel: 2,
                channels: 2,
            })
        );
    }

    #[kithara::test]
    fn logical_channels_preserve_ranged_stride_and_empty_channel_count() {
        let pools = pools_with_budget(64 * size_of::<f32>());
        let mut planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(4)).unwrap();
        planar
            .channel_mut(0)
            .unwrap()
            .copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        planar
            .channel_mut(1)
            .unwrap()
            .copy_from_slice(&[5.0, 6.0, 7.0, 8.0]);
        planar.resize_frames(FrameCount::new(3)).unwrap();
        {
            let mut channels = planar.view().range(1..3).unwrap().channels();
            assert_eq!(channels.len(), 2);
            assert_eq!(channels.next(), Some([2.0, 3.0].as_slice()));
            assert_eq!(channels.next(), Some([6.0, 7.0].as_slice()));
            assert_eq!(channels.next(), None);
        }

        planar.clear();
        assert_eq!(
            planar
                .view()
                .channels()
                .map(<[f32]>::len)
                .collect::<Vec<_>>(),
            [0, 0]
        );
    }

    #[kithara::test]
    fn extending_frames_preserves_initialized_spare_values_and_returns_the_range() {
        let pools = pools_with_budget(64 * size_of::<f32>());
        let mut planar = PlanarBuffer::new(&pools, stereo(), FrameCount::new(4)).unwrap();
        planar
            .channel_mut(0)
            .unwrap()
            .copy_from_slice(&[1.0, 2.0, 3.0, 4.0]);
        planar
            .channel_mut(1)
            .unwrap()
            .copy_from_slice(&[5.0, 6.0, 7.0, 8.0]);
        planar.resize_frames(FrameCount::new(2)).unwrap();
        assert_eq!(planar.extend_frames(FrameCount::new(2)).unwrap(), 2..4);
        assert_eq!(planar.channel(0).unwrap(), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(planar.channel(1).unwrap(), [5.0, 6.0, 7.0, 8.0]);
        assert!(matches!(
            planar.extend_frames(FrameCount::new(usize::MAX)),
            Err(SignalError::SampleCountOverflow { .. })
        ));
        assert_eq!(planar.frames(), FrameCount::new(4));
    }

    #[kithara::test]
    fn pool_capacity_failure_is_typed() {
        let exhausted = pools_with_budget(0);
        assert!(matches!(
            PlanarBuffer::new(&exhausted, stereo(), FrameCount::new(2)),
            Err(SignalError::PoolCapacity {
                required_samples: 4
            })
        ));
    }

    #[kithara::test]
    fn dropped_planar_storage_is_reused_by_the_injected_pool() {
        let pools = pools_with_budget(64 * size_of::<f32>());
        let first = PlanarBuffer::new(&pools, stereo(), FrameCount::new(8))
            .expect("first planar storage fits");
        let ptr = first.as_samples().as_ptr();
        drop(first);

        let reused = PlanarBuffer::new(&pools, stereo(), FrameCount::new(8))
            .expect("reused planar storage fits");
        assert_eq!(reused.as_samples().as_ptr(), ptr);
    }

    #[kithara::test]
    fn fixed_shape_releases_oversized_recycled_capacity() {
        let pools = pools_with_budget(64 * size_of::<f32>());
        let large =
            PlanarBuffer::new(&pools, stereo(), FrameCount::new(32)).expect("large buffer fits");
        drop(large);
        let mut small = PlanarBuffer::new(&pools, stereo(), FrameCount::new(8))
            .expect("small buffer reuses allocation");
        assert_eq!(small.samples.capacity(), 64);
        small.channel_mut(1).expect("right channel").fill(0.5);
        small.shrink_to_fit();
        assert_eq!(small.stride(), FrameCount::new(8));
        assert_eq!(small.channel(1).expect("right channel"), &[0.5; 8]);
        let sibling = PlanarBuffer::new(&pools, stereo(), FrameCount::new(24))
            .expect("released capacity admits sibling under the unchanged budget");
        assert_eq!(sibling.frames(), FrameCount::new(24));
    }

    #[kithara::test]
    fn shrinking_stride_preserves_each_logical_channel() {
        let pools = pools_with_budget(64 * size_of::<f32>());
        let mut buffer =
            PlanarBuffer::new(&pools, stereo(), FrameCount::new(8)).expect("prepared storage");
        buffer.channel_mut(0).expect("left channel").fill(0.25);
        buffer.channel_mut(1).expect("right channel").fill(0.5);
        buffer
            .resize_frames(FrameCount::new(3))
            .expect("shorter span");
        buffer.shrink_to_fit();
        assert_eq!(buffer.stride(), FrameCount::new(3));
        assert_eq!(buffer.as_samples(), &[0.25, 0.25, 0.25, 0.5, 0.5, 0.5]);
        buffer
            .resize_frames(FrameCount::new(0))
            .expect("empty span");
        buffer.shrink_to_fit();
        assert_eq!(buffer.stride(), FrameCount::new(0));
        assert!(buffer.as_samples().is_empty());
    }
}
