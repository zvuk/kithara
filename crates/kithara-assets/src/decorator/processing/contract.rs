use std::fmt::Debug;

use kithara_platform::sync::Arc;

pub trait ResourceProcessor: Send + Sync + Debug {
    fn begin(&self) -> Box<dyn ChunkSink>;

    fn identity(&self) -> &[u8];
}

pub trait ChunkSink: Send {
    /// # Errors
    /// Returns a message when the transform fails.
    fn process(&mut self, input: &[u8], output: &mut [u8], is_last: bool) -> Result<usize, String>;
}

pub type ProcessCtx = Arc<dyn ResourceProcessor>;
