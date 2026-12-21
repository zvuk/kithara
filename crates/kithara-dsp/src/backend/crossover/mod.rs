mod core;
mod section;
mod split;

#[cfg(test)]
mod tests;

pub(crate) use self::{
    core::{process_kernel, process_scalar},
    split::Split,
};
