mod ops;
mod scan;
mod transpose;

pub use ops::sanitize;
pub(in crate::backend) use ops::{
    blocks, crossfade_linear_kernel, div_kernel, first_quiet_kernel, mul_add_kernel,
    multiply_squared_kernel, narrow_kernel, ramp_kernel, sanitize_kernel, scale_in_place_kernel,
    store, update, vector,
};
pub(crate) use ops::{
    crossfade_linear, div, first_quiet, last_loud, mul_add, multiply_squared_in_place, ramp,
    scale_in_place,
};
pub(in crate::backend) use scan::{kernel as last_loud_kernel, padded};
pub(in crate::backend) use transpose::transpose;
