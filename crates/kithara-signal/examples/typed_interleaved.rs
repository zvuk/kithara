//! Example demonstrating checked typed projection from `InterleavedView`.

use std::num::NonZeroU32;

use kithara_signal::{AudioSpec, Bounded, ChannelLayout, FrameCount, InterleavedView, RatioBound};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let spec = AudioSpec::new(
        ChannelLayout::unspecified(2),
        NonZeroU32::new(48_000).ok_or("invalid rate")?,
    );
    let raw = [0.25_f32, -0.25, 0.5, -0.5];
    let view = InterleavedView::new(&raw, spec, FrameCount::new(2))?;
    let finite = view.try_as_samples()?;
    let unit = view.try_as_samples_with::<Bounded<RatioBound<1>>>()?;
    assert_eq!(finite.len(), unit.len());
    Ok(())
}
