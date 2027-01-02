mod binary;
mod document;

pub(crate) use binary::binary;
pub(crate) use document::{json_file, json_line};

#[cfg(test)]
mod tests;
