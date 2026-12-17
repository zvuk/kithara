/// Deterministic multi-value cycle used by effect primitive benches.
pub(crate) fn tone(frames: usize) -> Vec<f32> {
    [0.25, -0.125, 0.375, -0.5, 0.0625, 0.75, -0.25]
        .into_iter()
        .cycle()
        .take(frames)
        .collect()
}
