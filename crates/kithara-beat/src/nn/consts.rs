/// Frames discarded from each edge of predictions.
pub(super) const BORDER_SIZE: i64 = 6;
/// Frames per chunk (30 seconds at 50 fps).
pub(super) const CHUNK_SIZE: i64 = 1500;
/// Maximum homogeneous chunks per CPU batch (exported graph flattens batch and time).
pub(super) const CPU_MAX_BATCH_SIZE: usize = 1;
pub(super) const FPS: f32 = 50.0;
/// Logits whose neighbourhood maxima one scratch pass covers.
pub(super) const MAXIMA_SCRATCH: usize = 256;
/// Mel bins the model emits per frame.
pub(super) const MEL_BINS: usize = 128;
/// Effective step between chunks.
pub(super) const STRIDE: i64 = CHUNK_SIZE - 2 * BORDER_SIZE;
