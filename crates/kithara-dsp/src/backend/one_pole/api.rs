use crate::backend::route::{route, table};

/// Filters equal-length prepared views, with one state slot per plane.
pub(crate) fn low_pass(coefficient: f32, state: &mut [f32], planes: &mut [&mut [f32]]) -> usize {
    route!(table::one_pole_low_pass => (coefficient, state, planes))
}
