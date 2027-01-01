use kithara_signal::AudioSpec;

/// Real-time receiver for one planar stereo master block.
///
/// Both methods must run without allocation, blocking, or I/O.
pub trait LiveOutput: Send + 'static {
    /// Start accepting master blocks described by `spec`.
    ///
    /// The host can deliver a boundary during the audio callback. Queue it
    /// before the first block in the new format.
    fn reconfigure(&mut self, spec: AudioSpec);

    /// Receive up to `frames` samples from each planar channel.
    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]);
}

/// One master-output endpoint that fans each block out to independent outputs.
#[derive(Default)]
#[non_exhaustive]
pub struct OutputGroup {
    outputs: Vec<Box<dyn LiveOutput>>,
}

impl OutputGroup {
    /// Create an empty group. Outputs are added before the group reaches RT.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            outputs: Vec::new(),
        }
    }

    /// Append one output endpoint.
    pub fn push<O>(&mut self, output: O)
    where
        O: LiveOutput,
    {
        self.outputs.push(Box::new(output));
    }
}

impl LiveOutput for OutputGroup {
    fn reconfigure(&mut self, spec: AudioSpec) {
        for output in &mut self.outputs {
            output.reconfigure(spec);
        }
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        for output in &mut self.outputs {
            output.write_stereo(frames, left, right);
        }
    }
}
