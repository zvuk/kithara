//! One shared object carrying the graph every test binary would otherwise link
//! statically. Linking it dynamically keeps that code in a single image.
//!
//! Windows tests link their ordinary dependencies statically: exporting the
//! combined graph exceeds the PE import library's 65535-object limit.

#![cfg(not(target_os = "windows"))]

pub use kithara;
pub use kithara_integration_tests;
pub use kithara_test_fixtures;
pub use kithara_test_utils;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
