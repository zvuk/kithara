//! Counts and the Dice coefficient shared by the similarity passes.

pub(crate) fn count_f64(value: usize) -> f64 {
    u32::try_from(value).map_or_else(|_| f64::from(u32::MAX), f64::from)
}

/// Dice coefficient `2 * common / (left + right)`.
pub(crate) fn dice(common: usize, left: usize, right: usize) -> f64 {
    2.0 * count_f64(common) / count_f64(left + right)
}
