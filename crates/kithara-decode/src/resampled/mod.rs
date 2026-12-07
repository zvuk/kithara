mod decoder;
mod duration;

pub(crate) use decoder::wrap;

#[cfg(all(test, feature = "resample-rubato"))]
mod layout_tests;
